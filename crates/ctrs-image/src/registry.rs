//! Pulls images from and pushes them to OCI and Docker registries, with
//! the credentials `docker login` stored (the CLI sends them along).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::cancel::Cancel;
use crate::tags::{next_link, version_order};
use crate::reference::Reference;
use crate::store::{Image, Layer, OCI_INDEX, OCI_MANIFEST, RunConfig, Store, sha256_digest};
use crate::http_client::{Proxies, TlsSettings};
use crate::transport::{Body, Request, Transport, same_origin, with_query};

const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// The artifact types of the registry referrers moby's pull keeps for an
/// attestation: cosign signatures and sigstore bundles.
const SIGNATURES: [&str; 2] = ["application/vnd.dev.cosign.artifact.sig.v1+json", "application/vnd.dev.sigstore.bundle.v0.3+json"];

/// Layers downloaded at once. Registries and CDNs serve a few streams well;
/// more mostly adds contention.
const PARALLEL_LAYERS: usize = 4;

#[derive(Debug)]
pub enum Error {
    Http(String),
    Status { url: String, status: u16, body: String },
    NoPlatform { wanted: String, available: Vec<String> },
    Manifest(String),
    /// No such image or tag, in the words `docker pull` uses.
    NotFound(String),
    /// The registry did not resolve the reference for another reason, in
    /// the words of Docker's containerd store.
    Unresolved(String),
    /// The registry asks for a password and there is none to give.
    NoBasicCredentials,
    /// The registry turned the password down.
    CredentialsRefused,
    /// The request never reached the registry, in the words moby's
    /// containerd resolver uses (`failed to do request: Head "URL": ...`).
    Unreachable(String),
    /// The registry ended the TLS handshake with an alert, in such words.
    TurnedAway(String),
    /// The registry's certificate directory cannot be used.
    Certificates(String),
    /// The registry's `/v2/` answered a login with `status`, not 200.
    LoginRefused { url: String, status: u16 },
    Io(io::Error),
    /// Stopped by its [`Cancel`]; nothing was recorded.
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Http(e) => write!(f, "network error: {e}"),
            Error::Status { url, status, body } => {
                write!(f, "{url} returned HTTP {status}")?;
                if !body.is_empty() {
                    write!(f, ": {}", body.chars().take(200).collect::<String>())?;
                }
                Ok(())
            }
            Error::NoPlatform { wanted, available } => {
                write!(f, "no {wanted} image; available: {}", available.join(", "))
            }
            Error::Manifest(e) => write!(f, "unexpected manifest: {e}"),
            Error::NotFound(e) | Error::Unresolved(e) | Error::Unreachable(e) | Error::TurnedAway(e) | Error::Certificates(e) => write!(f, "{e}"),
            Error::NoBasicCredentials => write!(f, "authorization failed: no basic auth credentials"),
            Error::CredentialsRefused => write!(f, "unauthorized: incorrect username or password"),
            Error::LoginRefused { url, status } => write!(f, "login attempt to {url} failed with status: {status} {}", status_text(*status)),
            Error::Io(e) => write!(f, "{e}"),
            Error::Cancelled => write!(f, "pull cancelled"),
        }
    }
}

impl std::error::Error for Error {}

/// Go's `http.StatusText` for the statuses a registry answers a login with.
fn status_text(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// The platform to pull, e.g. `linux/arm64`. Normalized at the boundary:
/// aliases map to one canonical architecture name, `linux/arm64/v8` is the
/// baseline `linux/arm64`, and anything else unsupported or malformed is
/// refused, never silently rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
}

impl Platform {
    /// `linux/amd64`, `linux/arm64/v8`, `amd64`, `aarch64`, `x86_64`,
    /// `intel`, `linux/s390x`: the CLI's `--platform`. `arm64/v8` is
    /// baseline `arm64`, and another Linux architecture without a variant
    /// is pulled as Docker pulls it; a variant ctrs cannot keep, an extra
    /// component or a non-Linux OS is refused, never dropped.
    pub fn parse(s: &str) -> Option<Platform> {
        let s = s.trim().to_lowercase();
        let mut parts = s.split('/');
        let first = parts.next()?;
        let (os, arch) = match (parts.next(), parts.next()) {
            (None, _) => {
                let normalized = match first {
                    "arm64" | "aarch64" => "arm64",
                    "amd64" | "x86_64" | "x86-64" | "intel" => "amd64",
                    "386" | "i386" | "i686" => "386",
                    _ => return None,
                };
                ("linux", normalized)
            }
            (Some(arch), variant) => {
                // A third component or a trailing '/' is refused here.
                let normalized = match (arch, variant) {
                    // v8 is the arm64 baseline instruction set; nothing else
                    // exists for arm64 in the registries ctrs reads.
                    ("arm64" | "aarch64", Some("v8")) | ("arm64" | "aarch64", None) => "arm64",
                    ("amd64" | "x86_64" | "x86-64" | "intel", None) => "amd64",
                    ("386" | "i386" | "i686", None) => "386",
                    ("arm" | "armhf" | "armel", _) => return None,
                    (other, None) => return normalize_arch(other).filter(|_| first == "linux").map(|architecture| Platform { os: first.to_owned(), architecture }),
                    _ => return None,
                };
                (first, normalized)
            }
        };
        (os == "linux" && !arch.is_empty()).then(|| Platform { os: os.to_owned(), architecture: arch.to_owned() })
    }

    /// Linux on this machine's CPU architecture, which is what the guest runs.
    pub fn host_linux() -> Platform {
        let architecture = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "amd64",
            other => other,
        };
        Platform { os: "linux".into(), architecture: architecture.into() }
    }
}

/// One canonical name per architecture, where ctrs knows the aliases;
/// other nonempty names pass through verbatim (foreign records from
/// registries and archives load unchanged).
pub(crate) fn normalize_arch(s: &str) -> Option<String> {
    let s = s.trim().to_lowercase();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    Some(match s.as_str() {
        "x86_64" | "x86-64" | "intel" => "amd64".into(),
        "aarch64" => "arm64".into(),
        "i386" | "i686" => "386".into(),
        other => other.into(),
    })
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)
    }
}

/// A push's progress, for its layers alone: Docker shows no line for a
/// config or a manifest.
#[derive(Debug, Clone)]
pub enum PushProgress {
    Exists { digest: String },
    Uploading { digest: String, size: u64 },
    Pushed { digest: String },
    /// The image's index lists content this engine does not have, so only
    /// the image's own platform is pushed, as Docker's containerd store
    /// does: the index's descriptor and the manifest's, as the index lists
    /// it. Said once the registry has answered, before any layer.
    OnePlatform { index: serde_json::Value, manifest: serde_json::Value },
}

/// Docker layer media types, spelled the OCI way for an OCI manifest.
fn oci_layer_type(media_type: &str) -> &str {
    match media_type {
        "application/vnd.docker.image.rootfs.diff.tar.gzip" => "application/vnd.oci.image.layer.v1.tar+gzip",
        "application/vnd.docker.image.rootfs.diff.tar" => "application/vnd.oci.image.layer.v1.tar",
        other => other,
    }
}

/// The response if it is a success, else its status and body as an error.
fn ok(resp: crate::transport::Response, url: &str) -> Result<crate::transport::Response, Error> {
    let status = resp.status;
    if (200..300).contains(&status) {
        return Ok(resp);
    }
    let body = resp.text(64 << 10).unwrap_or_default();
    Err(Error::Status { url: url.to_owned(), status, body })
}

/// Where a pull also sends each layer's bytes as they download, so the
/// layer can be unpacked while the rest of it arrives.
pub trait LayerTee: Sync {
    /// A sink for one download of `layer`, or None to send it nowhere.
    fn open(&self, layer: &Layer) -> Option<Box<dyn LayerSink>>;
}

/// One download's bytes, in order. A sink dropped without
/// [`LayerSink::verified`] saw a download that failed, restarted from its
/// first byte, or did not match its digest: whatever it made of the bytes
/// must be thrown away.
pub trait LayerSink: Send {
    /// The next bytes of the blob. After an error the sink gets no more.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// The sink has had every byte, and the blob matched its digest.
    fn verified(self: Box<Self>);
}

/// A pull that sends its layers nowhere else.
#[derive(Debug)]
pub struct NoTee;

impl LayerTee for NoTee {
    fn open(&self, _: &Layer) -> Option<Box<dyn LayerSink>> {
        None
    }
}

#[derive(Debug, Clone)]
pub enum Progress {
    /// The registry has the reference: its manifest or index is here.
    Found,
    /// The manifest's layers and their bytes, how many of them are here,
    /// and whether its config and every layer are, as containerd checks a
    /// manifest's content before a pull fetches any of it.
    Resolved { layers: usize, bytes: u64, cached: usize, complete: bool },
    /// Each layer, in the manifest's order, once the manifest is read and
    /// before any downloads.
    Layer { digest: String, media_type: String, size: u64, cached: bool },
    /// Bytes of a layer so far, every half MB or so.
    Downloading { digest: String, got: u64, size: u64 },
    LayerDone { digest: String, bytes: u64, cached: bool },
    /// A blob of the platform's attestation other than its config, a
    /// statement, once it is here.
    Statement { digest: String, cached: bool },
}

/// What `docker login` saved, as the CLI sends it in `X-Registry-Auth`
/// (base64url JSON) and in `POST /auth`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Credentials {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// `base64(user:password)`, which some clients send instead.
    #[serde(default)]
    pub auth: String,
    #[serde(default, rename = "serveraddress")]
    pub server_address: String,
    /// An OAuth refresh token from an earlier login.
    #[serde(default, rename = "identitytoken")]
    pub identity_token: String,
    /// A bearer token to use as is.
    #[serde(default, rename = "registrytoken")]
    pub registry_token: String,
}

impl Credentials {
    /// Decodes an `X-Registry-Auth` header. Empty or unreadable means none.
    pub fn from_header(header: &str) -> Option<Credentials> {
        let json = crate::b64::decode(header.trim())?;
        let mut c: Credentials = serde_json::from_slice(&json).ok()?;
        if c.username.is_empty() && !c.auth.is_empty() {
            let pair = crate::b64::decode(&c.auth).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
            if let Some((u, p)) = pair.split_once(':') {
                c.username = u.to_owned();
                c.password = p.to_owned();
            }
        }
        (!c.username.is_empty() || !c.identity_token.is_empty() || !c.registry_token.is_empty()).then_some(c)
    }

    fn basic(&self) -> Option<String> {
        (!self.username.is_empty()).then(|| format!("Basic {}", crate::b64::encode(format!("{}:{}", self.username, self.password).as_bytes())))
    }
}

/// A client is cheap: the connection pool, the tokens and what each
/// registry's auth challenge said are shared by the whole process (below),
/// so the next pull skips the handshakes and token round trips this one made.
#[derive(Debug)]
pub struct Client {
    transport: Transport,
    /// The transports of the registries asked so far that the program has
    /// certificates for.
    own: Mutex<HashMap<String, Transport>>,
    /// The scheme that each insecure registry answers.
    schemes: Mutex<HashMap<String, &'static str>>,
    credentials: Option<Credentials>,
    mirrors: RegistryMirrors,
    endpoint: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryMirrors(Vec<String>);

impl RegistryMirrors {
    pub fn parse(values: &[String]) -> io::Result<Self> {
        let mut mirrors = Vec::new();
        for value in values {
            let Some((scheme, rest)) = value.split_once("://") else {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid mirror: no scheme specified for {value:?}")));
            };
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid mirror: unsupported scheme {scheme:?} in {value:?}")));
            }
            if rest.split('/').next().is_some_and(|authority| authority.contains('@')) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid mirror: username/password not allowed"));
            }
            let (without_fragment, fragment) = value.split_once('#').unwrap_or((value, ""));
            let (without_query, query) = without_fragment.split_once('?').unwrap_or((without_fragment, ""));
            if !query.is_empty() || !fragment.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid mirror: query or fragment in {value:?}")));
            }
            let bytes = value.as_bytes();
            let invalid_escape = bytes.iter().enumerate().any(|(i, b)| {
                *b == b'%' && !(bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit) && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit))
            });
            if invalid_escape || (!rest.is_empty() && without_query.parse::<http::Uri>().is_err()) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid mirror: {value:?} is not a valid URI")));
            }
            let normalized = format!("{}/", value.strip_suffix('/').unwrap_or(value));
            if !mirrors.contains(&normalized) {
                mirrors.push(normalized);
            }
        }
        Ok(Self(mirrors))
    }

    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the program keeps its proxy settings, read for each request.
pub type ProxySource = fn() -> Proxies;
static PROXY_SOURCE: std::sync::OnceLock<ProxySource> = std::sync::OnceLock::new();

/// Called once by the daemon, so every client follows its proxy settings.
pub fn set_proxy_source(f: ProxySource) {
    let _ = PROXY_SOURCE.set(f);
}

/// The certificates that the program has for the registry `host[:port]`:
/// authorities trusted besides the system's, and its own to present.
pub type CertificateSource = fn(&str) -> Result<Option<TlsSettings>, String>;
static CERTIFICATE_SOURCE: std::sync::OnceLock<CertificateSource> = std::sync::OnceLock::new();

/// Called once by the daemon, so every client finds the certificates.
pub fn set_certificate_source(f: CertificateSource) {
    let _ = CERTIFICATE_SOURCE.set(f);
}

/// The proxies a request to `host` may go through: none for a registry on
/// this machine, whatever its name.
pub(crate) fn proxies(host: &str) -> Proxies {
    match PROXY_SOURCE.get() {
        Some(source) if !crate::reference::is_local(host) => source(),
        _ => Proxies::none(),
    }
}

/// Whether a request for `url` goes through a proxy.
pub fn goes_through_proxy(url: &str) -> bool {
    crate::transport::Route::to(url).proxy().is_some()
}

/// The authority part of an absolute http(s) URL, without userinfo.
fn host_of(url: &str) -> Option<String> {
    let after = url.split_once("://")?.1;
    let authority = after.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = if let Some(rest) = authority.strip_prefix('[') {
        // Keep the brackets: is_local expects `[::1]` for IPv6.
        format!("[{}]", rest.split(']').next()?)
    } else {
        authority.split(':').next()?.to_owned()
    };
    (!host.is_empty()).then_some(host)
}

fn realm_is_secure(realm: &str, registry: &str) -> bool {
    if realm.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) {
        return true;
    }
    if !realm.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) {
        return false;
    }
    let authority = realm[7..].split(['/', '?', '#']).next().unwrap_or_default();
    (crate::reference::is_local(registry) && host_of(realm).is_some_and(|h| crate::reference::is_local(&h)))
        || (!authority.contains('@') && crate::insecure::is_set(registry) && crate::insecure::is_set(authority))
}

/// The process's one transport. The h12tiny backend keeps no pool (every
/// request pays TCP+TLS), so there is nothing to rebuild when the proxy
/// settings change.
fn shared_transport() -> Transport {
    static T: std::sync::OnceLock<Transport> = std::sync::OnceLock::new();
    T.get_or_init(Transport::shared_h12tiny).clone()
}

/// Bearer tokens (and Basic answers) by registry, repository, actions and
/// who asked, with when each stops being used. A registry says how long a
/// token lasts (`expires_in`, 60 s if it doesn't; Docker Hub gives 300 s).
static TOKENS: std::sync::LazyLock<Mutex<HashMap<String, (String, Instant)>>> = std::sync::LazyLock::new(Default::default);

/// Each registry's last bearer challenge without its scope, so a pull from
/// a registry seen before asks for its token straight away instead of
/// first sending a request only to be told where the token server is.
static CHALLENGES: std::sync::LazyLock<Mutex<HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);

/// What Docker Hub answers every anonymous request with, so even the first
/// pull from it can fetch the token while it connects to the registry. If
/// Hub ever changes it, the registry's own challenge takes over.
const DOCKER_HUB_CHALLENGE: &str = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io""#;

/// Manifests fetched by digest, which never change: re-pulling an image
/// (after `rmi`, or the same image under another tag) skips that round trip.
/// Kept per repository and per who asked (`manifest_key`), so a manifest
/// read with one repository's access, or with credentials, is not handed
/// out for another repository or to an anonymous pull.
static MANIFESTS: std::sync::LazyLock<Mutex<ManifestCache>> = std::sync::LazyLock::new(Default::default);

#[derive(Default)]
struct ManifestCache {
    by_digest: HashMap<String, (Vec<u8>, String)>,
    bytes: usize,
}

impl ManifestCache {
    /// Real manifests are a few KB; this holds hundreds.
    const MAX_BYTES: usize = 4 << 20;

    fn get(&self, key: &str) -> Option<(Vec<u8>, String)> {
        self.by_digest.get(key).cloned()
    }

    /// Keeps `bytes` under `key` if they are what `digest` names.
    fn put(&mut self, key: &str, digest: &str, bytes: &[u8], media_type: &str) {
        if bytes.len() > Self::MAX_BYTES || sha256_digest(bytes) != digest {
            return;
        }
        if self.bytes + bytes.len() > Self::MAX_BYTES {
            self.by_digest.clear();
            self.bytes = 0;
        }
        if self.by_digest.insert(key.to_owned(), (bytes.to_vec(), media_type.to_owned())).is_none() {
            self.bytes += bytes.len();
        }
    }
}

/// The longest a token is used, whatever the registry says: its
/// `expires_in` is untrusted, and `u64::MAX` seconds overflowed the
/// deadline (a panic, so the daemon went down).
const MAX_TOKEN_TTL: Duration = Duration::from_secs(3600);

/// How long to use a token the registry says lasts `ttl`: a little less,
/// so one is not sent just as it runs out, and never over an hour.
fn token_lifetime(ttl: Duration) -> Duration {
    let ttl = ttl.min(MAX_TOKEN_TTL);
    ttl - ttl / 10
}

/// A bearer challenge reduced to its realm and service: the scope it named
/// was for the repository that request was about.
fn without_scope(challenge: &str) -> Option<String> {
    if !challenge.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("bearer ")) {
        return None;
    }
    let p = parse_challenge(&challenge[7..]);
    let realm = p.get("realm")?;
    Some(match p.get("service") {
        Some(service) => format!(r#"Bearer realm="{realm}",service="{service}""#),
        None => format!(r#"Bearer realm="{realm}""#),
    })
}

/// Tries a blob download gets in a row without receiving anything.
const BLOB_TRIES: u32 = 5;

/// A failure worth trying again: the network (a reset, a stall, a refused
/// or timed-out connect) or the registry being briefly unwell, not an
/// answer that will be the same next time.
fn transient(e: &Error) -> bool {
    match e {
        Error::Http(_) | Error::Unreachable(_) => true,
        Error::Status { status, .. } => *status >= 500 || *status == 408 || *status == 429,
        Error::Io(e) => {
            matches!(
                e.kind(),
                io::ErrorKind::TimedOut
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
            )
        }
        _ => false,
    }
}

/// A pooled connection the server closed just as it was reused: the request
/// never got an answer and is safe to send again on a new connection.
fn stale(e: &Error) -> bool {
    const CLOSED: [io::ErrorKind; 4] = [io::ErrorKind::ConnectionReset, io::ErrorKind::ConnectionAborted, io::ErrorKind::BrokenPipe, io::ErrorKind::UnexpectedEof];
    match e {
        Error::Io(e) => CLOSED.contains(&e.kind()),
        // The backend connects fresh each time, so only a failure before any
        // bytes were sent is worth one automatic retry.
        Error::Http(msg) => msg.starts_with("h12tiny Connect:") || msg.starts_with("h12tiny Timeout:"),
        Error::Unreachable(_) => true,
        _ => false,
    }
}

impl Client {
    pub fn new() -> Client {
        Client { transport: shared_transport(), own: Mutex::default(), schemes: Mutex::default(), credentials: None, mirrors: RegistryMirrors::default(), endpoint: None }
    }

    pub fn with_mirrors(mut self, mirrors: RegistryMirrors) -> Client {
        self.mirrors = mirrors;
        self
    }

    fn api_base(&self, r: &Reference) -> String {
        self.endpoint.as_ref().map(|s| s.strip_suffix('/').unwrap_or(s).to_owned()).unwrap_or_else(|| self.base_of(&r.registry).unwrap_or_else(|| r.api_base()))
    }

    /// Where a registry that was set as insecure answers: over HTTPS, else
    /// over plain HTTP. One that ends the TLS handshake itself, for want of
    /// a client certificate say, speaks HTTPS, and so does one whose own
    /// certificates cannot be read: the next request says why. None for any
    /// other registry, which is never asked over plain HTTP.
    fn base_of(&self, registry: &str) -> Option<String> {
        if !crate::insecure::is_set(registry) {
            return None;
        }
        let known = self.schemes.lock().unwrap_or_else(|e| e.into_inner()).get(registry).copied();
        let scheme = known.unwrap_or_else(|| {
            let scheme = match self.send(registry, Request::get(format!("https://{registry}/v2/"))) {
                Ok(_) | Err(Error::TurnedAway(_) | Error::Certificates(_)) => "https",
                Err(_) => "http",
            };
            self.schemes.lock().unwrap_or_else(|e| e.into_inner()).insert(registry.to_owned(), scheme);
            scheme
        });
        Some(format!("{scheme}://{registry}"))
    }

    fn registry_key<'a>(&'a self, r: &'a Reference) -> &'a str {
        self.endpoint.as_deref().unwrap_or(&r.registry)
    }

    fn mirror_client(&self, mirror: &str) -> Client {
        Client { transport: self.transport.clone(), own: Mutex::default(), schemes: Mutex::default(), credentials: None, mirrors: RegistryMirrors::default(), endpoint: Some(mirror.to_owned()) }
    }

    /// Sends a request that `registry` is asked for, or that it sent this
    /// client to: a token's realm, a blob's storage. Its certificates hold
    /// for these too, as in Docker, and are read once per client.
    fn send(&self, registry: &str, req: Request) -> Result<crate::transport::Response, Error> {
        let host = registry.split_once("://").map_or(registry, |(_, rest)| rest).split('/').next().unwrap_or_default();
        let Some(source) = CERTIFICATE_SOURCE.get().filter(|_| registry != "docker.io") else { return self.transport.send(req) };
        let known = self.own.lock().unwrap_or_else(|e| e.into_inner()).get(host).cloned();
        let transport = match known {
            Some(transport) => transport,
            None => {
                let transport = match source(host).map_err(Error::Certificates)? {
                    Some(settings) => Transport::with_tls(&settings)?,
                    None => self.transport.clone(),
                };
                self.own.lock().unwrap_or_else(|e| e.into_inner()).insert(host.to_owned(), transport.clone());
                transport
            }
        };
        transport.send(req)
    }

    /// Who the tokens are for: a fingerprint of the credentials, so one
    /// user's token is never sent for another, or for an anonymous pull.
    fn who(&self) -> String {
        match &self.credentials {
            None => "-".into(),
            Some(c) => sha256_digest(format!("{}\0{}\0{}\0{}", c.username, c.password, c.identity_token, c.registry_token).as_bytes()),
        }
    }

    fn token_key(&self, r: &Reference, actions: &str) -> String {
        format!("{}/{} {actions} {}", self.registry_key(r), r.repository, self.who())
    }

    fn manifest_key(&self, r: &Reference, reference: &str) -> String {
        format!("{}/{}@{reference} {}", self.registry_key(r), r.repository, self.who())
    }

    fn cached_token(key: &str) -> Option<String> {
        let mut tokens = TOKENS.lock().unwrap_or_else(|e| e.into_inner());
        match tokens.get(key) {
            Some((header, until)) if Instant::now() < *until => Some(header.clone()),
            Some(_) => {
                tokens.remove(key);
                None
            }
            None => None,
        }
    }

    fn remember_token(key: String, header: String, ttl: Duration) {
        let mut tokens = TOKENS.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        tokens.retain(|_, (_, until)| now < *until);
        let Some(until) = now.checked_add(token_lifetime(ttl)) else { return };
        tokens.insert(key, (header, until));
    }

    /// Before a pull's first request: when there is no token for it yet but
    /// the registry's challenge is known, gets the token while a connection
    /// to the registry opens, rather than connecting, being refused and
    /// only then asking for a token. Saves a round trip and overlaps the
    /// handshakes. A failed token is left to the usual path, which reports
    /// it; a registry that cannot be reached at all is reported at once,
    /// rather than waiting out the connect timeout a second time.
    fn warm_up(&self, r: &Reference, actions: &str) -> Result<(), Error> {
        let key = self.token_key(r, actions);
        if self.credentials.as_ref().is_some_and(|c| !c.registry_token.is_empty()) || Self::cached_token(&key).is_some() {
            return Ok(());
        }
        let known = CHALLENGES.lock().unwrap_or_else(|e| e.into_inner()).get(self.registry_key(r)).cloned();
        let Some(challenge) = known.or_else(|| (self.endpoint.is_none() && r.registry == "docker.io").then(|| DOCKER_HUB_CHALLENGE.to_owned())) else { return Ok(()) };
        // The token pre-fetch is all that pays off when connections cannot
        // be reused: a challenge already known lets the first request skip
        // the 401 round trip.
        if let Ok((header, ttl)) = self.answer(&challenge, &format!("repository:{}:{actions}", r.repository), &r.registry) {
            Self::remember_token(key, header, ttl);
        }
        Ok(())
    }

    /// GETs `url`, following redirects: the body of a `docker import` from
    /// a URL. A status of 400 or more is [`Error::Status`], with the start
    /// of the body.
    pub fn fetch_url(&self, url: &str) -> Result<Box<dyn Read + Send>, Error> {
        let r = self.transport.send(Request::get(url.to_owned()))?;
        if r.status >= 400 {
            let status = r.status;
            let mut body = Vec::new();
            r.into_reader().take(4096).read_to_end(&mut body).map_err(Error::Io)?;
            return Err(Error::Status { url: url.to_owned(), status, body: String::from_utf8_lossy(&body).into_owned() });
        }
        Ok(r.into_reader())
    }

    /// The same client, authenticating as `credentials`.
    pub fn with_credentials(mut self, credentials: Option<Credentials>) -> Client {
        self.credentials = credentials;
        self
    }

    /// Pulls `reference` for `platform` into `store` and records it in the
    /// image index; the name records the host platform instead when its
    /// root's content for that is here. Layers already in the store are not
    /// downloaded again.
    pub fn pull(
        &self,
        store: &Store,
        reference: &Reference,
        platform: &Platform,
        progress: &(dyn Fn(Progress) + Sync),
    ) -> Result<Image, Error> {
        self.pull_with(store, reference, platform, progress, &NoTee, &Cancel::new())
    }

    /// [`Client::pull`] that `cancel` can stop from another thread: it then
    /// ends with [`Error::Cancelled`], its downloads stopped and no image
    /// recorded. Layers it finished stay in the store, for the next pull.
    /// Each layer it downloads also goes to `tee` as it arrives.
    pub fn pull_with(
        &self,
        store: &Store,
        reference: &Reference,
        platform: &Platform,
        progress: &(dyn Fn(Progress) + Sync),
        tee: &dyn LayerTee,
        cancel: &Cancel,
    ) -> Result<Image, Error> {
        if reference.registry == "docker.io" {
            for mirror in self.mirrors.as_slice() {
                let client = self.mirror_client(mirror);
                match client.pull_from_endpoint(store, reference, platform, progress, tee, cancel) {
                    Ok(image) => return Ok(image),
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(_) if cancel.is_cancelled() => return Err(Error::Cancelled),
                    Err(e) => eprintln!("ctrs: registry mirror {mirror} failed: {e}; trying the next endpoint"),
                }
            }
        }
        self.pull_from_endpoint(store, reference, platform, progress, tee, cancel)
    }

    fn pull_from_endpoint(
        &self,
        store: &Store,
        reference: &Reference,
        platform: &Platform,
        progress: &(dyn Fn(Progress) + Sync),
        tee: &dyn LayerTee,
        cancel: &Cancel,
    ) -> Result<Image, Error> {
        let _on = cancel.enter();
        let stopped = |e: Error| if cancel.is_cancelled() { Error::Cancelled } else { e };
        self.warm_up(reference, "pull").map_err(stopped)?;
        let (bytes, media_type) = self
            .manifest(reference, &reference.reference)
            .map_err(|e| not_found(stopped(e), reference))
            .map_err(|e| resolve_failed(e, reference))?;
        // A pull by digest must get exactly that content, whether it is a
        // single manifest or a multi-arch index. Without this, a registry
        // could answer a pinned digest with any index naming any children.
        if reference.is_digest() && sha256_digest(&bytes) != reference.reference {
            return Err(Error::Manifest("manifest failed digest check".into()));
        }
        progress(Progress::Found);
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| Error::Manifest(e.to_string()))?;

        // An index lists one manifest per platform; pick ours and fetch it.
        let index_digest = manifest.manifests.is_some().then(|| sha256_digest(&bytes));
        let (manifest, digest, platform_bytes, attestation) = if let Some(entries) = manifest.manifests {
            let wanted = entries
                .iter()
                .filter_map(|m| Some((m, m.platform.as_ref()?)))
                .filter(|(_, p)| p.os == platform.os && p.architecture == platform.architecture)
                .min_by_key(|(_, p)| !crate::store::is_baseline(&p.variant))
                .map(|(m, _)| m);
            let Some(entry) = wanted else {
                return Err(Error::NoPlatform {
                    wanted: platform.to_string(),
                    available: entries
                        .iter()
                        .filter_map(|m| m.platform.as_ref())
                        .filter(|p| p.os != "unknown")
                        .map(|p| format!("{}/{}", p.os, p.architecture))
                        .collect(),
                });
            };
            let (child, _) = self.manifest(reference, &entry.digest).map_err(stopped)?;
            if sha256_digest(&child) != entry.digest {
                return Err(Error::Manifest(format!("manifest {} failed digest check", entry.digest)));
            }
            let m: Manifest = serde_json::from_slice(&child).map_err(|e| Error::Manifest(e.to_string()))?;
            let attestation = entries.iter().find(|a| a.attests(&entry.digest)).map(|a| a.digest.clone());
            (m, entry.digest.clone(), Some(child), attestation)
        } else {
            if reference.is_digest() && sha256_digest(&bytes) != reference.reference {
                return Err(Error::Manifest("manifest failed digest check".into()));
            }
            (manifest, sha256_digest(&bytes), None, None)
        };
        let (Some(config), Some(layers)) = (manifest.config, manifest.layers) else {
            return Err(Error::Manifest(format!("{media_type} has no config or layers")));
        };

        let layers: Vec<Layer> = layers
            .into_iter()
            .map(|l| Layer { digest: l.digest, size: l.size, media_type: l.media_type })
            .collect();
        let lease = store.lease();
        let cached = layers.iter().filter(|l| store.has_blob(&l.digest, l.size)).count();
        let complete = cached == layers.len() && store.has_blob(&config.digest, config.size);
        progress(Progress::Resolved { layers: layers.len(), bytes: layers.iter().map(|l| l.size).sum(), cached, complete });
        for l in &layers {
            progress(Progress::Layer { digest: l.digest.clone(), media_type: l.media_type.clone(), size: l.size, cached: store.has_blob(&l.digest, l.size) });
        }

        // Download missing layers in parallel, with a fixed number of workers
        // pulling from a shared queue, the largest first: the pull takes as
        // long as its slowest stream, so the big layer must not start last.
        let mut queue = layers.iter().collect::<Vec<_>>();
        queue.sort_by_key(|l| l.size);
        let queue = Mutex::new(queue);
        let first_error: Mutex<Option<Error>> = Mutex::new(None);
        std::thread::scope(|s| {
            // The config, alongside the layers rather than before them: it is
            // small, and fetching it first cost a round trip to the registry
            // and one to its CDN before any layer started. The config is
            // verified the moment it lands: os and architecture are required
            // and must name the selected platform — a mismatch fails the
            // pull before any layer completes the update.
            s.spawn(|| {
                let _on = cancel.enter();
                let done = (|| -> Result<(), Error> {
                    if !lease.has_blob(&config.digest, config.size) {
                        // Bounded: the manifest declares the size, and a config is small.
                        let result = self.download_with(&lease, reference, &config.digest, crate::store::MAX_CONFIG, &|_| {}, None, cancel)?;
                        if result != config.size {
                            return Err(Error::Manifest(format!("config {} is {result} bytes, the manifest says {}", config.digest, config.size)));
                        }
                    }
                    let bytes = store.read_config(&config.digest)?;
                    let not_json = |e| Error::Manifest(format!("image config is not JSON: {e}"));
                    crate::archive::check_config(&serde_json::from_slice(&bytes).map_err(not_json)?).map_err(|e| Error::Manifest(e.to_string()))?;
                    let cfg: ImageConfig = serde_json::from_slice(&bytes).map_err(not_json)?;
                    verify_config_against(&cfg, platform)
                })();
                if let Err(e) = done {
                    first_error.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                }
            });
            for _ in 0..PARALLEL_LAYERS.min(layers.len()) {
                s.spawn(|| {
                    let _on = cancel.enter();
                    loop {
                        let Some(layer) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop() else { return };
                        if cancel.is_cancelled() || first_error.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                            return;
                        }
                        let cached = lease.has_blob(&layer.digest, layer.size);
                        let result = if cached {
                            Ok(layer.size)
                        } else {
                            let on_bytes = |got| progress(Progress::Downloading { digest: layer.digest.clone(), got, size: layer.size });
                            self.download_with(&lease, reference, &layer.digest, u64::MAX, &on_bytes, tee.open(layer), cancel)
                        };
                        match result {
                            Ok(bytes) => progress(Progress::LayerDone { digest: layer.digest.clone(), bytes, cached }),
                            Err(e) => {
                                first_error.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                                return;
                            }
                        }
                    }
                });
            }
        });
        // Cancelled: whatever a stopped download said, that's why.
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if let Some(e) = first_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        let attestation = match attestation {
            Some(d) => Some((self.fetch_attestation(&lease, reference, &d, progress, cancel).map_err(stopped)?, d)),
            None => None,
        };
        let signatures = match &attestation {
            Some((_, d)) => self.fetch_signatures(&lease, reference, d, cancel).map_err(stopped)?,
            None => Vec::new(),
        };
        // The record was verified when the config landed; re-read it for
        // the image metadata (created, run command).
        let cfg_bytes = store.read_config(&config.digest)?;
        let cfg: ImageConfig = serde_json::from_slice(&cfg_bytes).map_err(|e| Error::Manifest(e.to_string()))?;

        let run = cfg.config.unwrap_or_default();
        let root = sha256_digest(&bytes);
        let image = Image {
            name: reference.short(),
            digest,
            index_digest,
            config_digest: config.digest,
            size: layers.iter().map(|l| l.size).sum(),
            layers,
            platform: platform.to_string(),
            created: cfg.created.unwrap_or_default(),
            pulled_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            config: RunConfig {
                env: run.env.unwrap_or_default(),
                entrypoint: run.entrypoint.unwrap_or_default(),
                cmd: run.cmd.unwrap_or_default(),
                working_dir: run.working_dir.unwrap_or_default(),
                user: run.user.unwrap_or_default(),
            },
            root: Some(root.clone()),
        };
        // The last moment a cancel can stop it: after this it is pulled.
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        keep_manifest(&lease, &root, &bytes)?;
        if let Some(child) = &platform_bytes {
            keep_manifest(&lease, &image.digest, child)?;
        }
        if let Some((bytes, digest)) = &attestation {
            keep_manifest(&lease, digest, bytes)?;
            for (signature, bytes) in &signatures {
                keep_manifest(&lease, signature, bytes)?;
            }
            store.add_referrers(digest, signatures.iter().map(|(d, _)| d.clone()).collect())?;
        }
        // Docker's containerd store runs a name as the host platform of its
        // index whenever that platform's content is here.
        let host = Platform::host_linux();
        let record = if *platform == host { image.clone() } else { store.platform_image(&image, &host)?.unwrap_or_else(|| image.clone()) };
        store.put_image(record)?;
        store.add_source(&root, reference)?;
        Ok(image)
    }

    /// The attestation manifest `digest` of the platform a pull selected,
    /// with its config and layers fetched into the store under `lease`, as
    /// containerd fetches it with that platform. Returns its bytes.
    fn fetch_attestation(&self, lease: &crate::store::Lease, r: &Reference, digest: &str, progress: &(dyn Fn(Progress) + Sync), cancel: &Cancel) -> Result<Vec<u8>, Error> {
        let (bytes, _) = self.manifest(r, digest)?;
        if sha256_digest(&bytes) != digest {
            return Err(Error::Manifest(format!("manifest {digest} failed digest check")));
        }
        let m: Manifest = serde_json::from_slice(&bytes).map_err(|e| Error::Manifest(e.to_string()))?;
        let statements = m.layers.iter().flatten();
        for (blob, statement) in m.config.iter().map(|c| (c, false)).chain(statements.map(|l| (l, true))) {
            let cached = lease.has_blob(&blob.digest, blob.size);
            if !cached {
                let got = self.download_with(lease, r, &blob.digest, blob.size, &|_| {}, None, cancel)?;
                if got != blob.size {
                    return Err(Error::Manifest(format!("blob {} is {got} bytes, the manifest says {}", blob.digest, blob.size)));
                }
            }
            if statement {
                progress(Progress::Statement { digest: blob.digest.clone(), cached });
            }
        }
        Ok(bytes)
    }

    /// The registry's signatures of the attestation `digest` a pull
    /// fetched, as moby's pull asks for them: its referrers that are cosign
    /// signatures or sigstore bundles, each fetched with its config and
    /// layers into the store under `lease`. Returns each manifest's digest
    /// and bytes.
    fn fetch_signatures(&self, lease: &crate::store::Lease, r: &Reference, digest: &str, cancel: &Cancel) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let Some(index) = self.referrers(r, digest)? else { return Ok(Vec::new()) };
        let listed: Referrers = serde_json::from_slice(&index).map_err(|e| Error::Manifest(format!("referrers of {digest}: {e}")))?;
        let mut out = Vec::new();
        for referrer in listed.manifests.iter().filter(|m| SIGNATURES.contains(&m.artifact_type.as_str()) && m.media_type == OCI_MANIFEST) {
            let (bytes, _) = self.manifest(r, &referrer.digest)?;
            if sha256_digest(&bytes) != referrer.digest {
                return Err(Error::Manifest(format!("manifest {} failed digest check", referrer.digest)));
            }
            let m: Manifest = serde_json::from_slice(&bytes).map_err(|e| Error::Manifest(e.to_string()))?;
            for blob in m.config.iter().chain(m.layers.iter().flatten()) {
                if !lease.has_blob(&blob.digest, blob.size) {
                    let got = self.download_with(lease, r, &blob.digest, blob.size, &|_| {}, None, cancel)?;
                    if got != blob.size {
                        return Err(Error::Manifest(format!("blob {} is {got} bytes, the manifest says {}", blob.digest, blob.size)));
                    }
                }
            }
            out.push((referrer.digest.clone(), bytes));
        }
        Ok(out)
    }

    /// The index of `digest`'s referrers, as containerd asks for it: the
    /// referrers API, else, after any failure there, the `sha256-HEX` tag
    /// of the OCI fallback; None if that tag is not there either.
    fn referrers(&self, r: &Reference, digest: &str) -> Result<Option<Vec<u8>>, Error> {
        let api = format!("{}/v2/{}/referrers/{digest}", self.api_base(r), r.repository);
        if let Ok(resp) = self.get(r, &api, Some(OCI_INDEX)) {
            return Ok(Some(resp.bytes(4 << 20)?));
        }
        let tag = format!("{}/v2/{}/manifests/{}", self.api_base(r), r.repository, digest.replacen(':', "-", 1));
        match self.get(r, &tag, Some(OCI_INDEX)) {
            Ok(resp) => Ok(Some(resp.bytes(4 << 20)?)),
            Err(Error::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn manifest(&self, r: &Reference, reference: &str) -> Result<(Vec<u8>, String), Error> {
        let by_digest = reference.starts_with("sha256:");
        let key = self.manifest_key(r, reference);
        if by_digest && let Some(hit) = MANIFESTS.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Ok(hit);
        }
        let url = format!("{}/v2/{}/manifests/{reference}", self.api_base(r), r.repository);
        let resp = self.get(r, &url, Some(ACCEPT))?;
        let media_type = resp.header("content-type").unwrap_or_default().to_owned();
        let bytes = resp.bytes(4 << 20)?;
        if by_digest {
            MANIFESTS.lock().unwrap_or_else(|e| e.into_inner()).put(&key, reference, &bytes, &media_type);
        }
        Ok((bytes, media_type))
    }

    /// Streams one blob into the store under `lease`, verifying its digest. Returns its size.
    #[cfg(test)]
    fn download(&self, lease: &crate::store::Lease, r: &Reference, digest: &str, on_bytes: &dyn Fn(u64)) -> Result<u64, Error> {
        self.download_with(lease, r, digest, u64::MAX, on_bytes, None, &Cancel::new())
    }

    /// Downloads a blob, telling `on_bytes` how much has arrived every
    /// half MB, so a pull can show a progress bar. A connection that drops
    /// or stalls is resumed from where it got to
    /// (a `Range` request; from the start if the server ignores it), as
    /// Docker retries a layer, up to [`BLOB_TRIES`] times in a row without
    /// progress. Refuses bodies over `max` bytes, and stops (removing what
    /// it wrote) once `cancel` is. `sink` gets the bytes too, until a
    /// write to it fails or the download starts over; it hears the blob was
    /// verified only if it had all of it.
    fn download_with(
        &self,
        lease: &crate::store::Lease,
        r: &Reference,
        digest: &str,
        max: u64,
        on_bytes: &dyn Fn(u64),
        mut sink: Option<Box<dyn LayerSink>>,
        cancel: &Cancel,
    ) -> Result<u64, Error> {
        let url = format!("{}/v2/{}/blobs/{digest}", self.api_base(r), r.repository);
        let mut out = lease.blob_writer(digest)?;
        let mut buf = vec![0u8; 256 * 1024];
        let (mut got, mut told) = (0u64, 0u64);
        let mut failed = 0;
        loop {
            let before = got;
            let result = (|| -> Result<(), Error> {
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                let resp = self.get_from(r, &url, got)?;
                if got > 0 && resp.status != 206 {
                    // The whole blob again: start over, without the sink,
                    // which has the bytes before.
                    out = lease.blob_writer(digest)?;
                    (got, told) = (0, 0);
                    sink = None;
                }
                let remaining = max.saturating_sub(got);
                let mut body = resp.into_reader().take(remaining.saturating_add(1));
                loop {
                    let n = body.read(&mut buf)?;
                    // A shut-down connection reads as an early end.
                    if cancel.is_cancelled() {
                        return Err(Error::Cancelled);
                    }
                    if n == 0 {
                        return Ok(());
                    }
                    out.write_all(&buf[..n])?;
                    if let Some(s) = sink.as_mut()
                        && s.write(&buf[..n]).is_err()
                    {
                        sink = None;
                    }
                    got += n as u64;
                    if got > max {
                        return Err(Error::Io(io::Error::new(io::ErrorKind::InvalidData, "body exceeds limit")));
                    }
                    if got - told >= 512 * 1024 {
                        on_bytes(got);
                        told = got;
                    }
                }
            })();
            match result {
                Ok(()) => {
                    let size = out.finish()?;
                    if let Some(s) = sink {
                        s.verified();
                    }
                    return Ok(size);
                }
                Err(_) if cancel.is_cancelled() => return Err(Error::Cancelled),
                Err(e) if transient(&e) => {
                    failed = if got > before { 1 } else { failed + 1 };
                    if failed >= BLOB_TRIES {
                        return Err(e);
                    }
                    cancel.sleep(Duration::from_millis(500 << (failed - 1).min(4)));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// GET a blob from byte `from` on (all of it from 0).
    fn get_from(&self, r: &Reference, url: &str, from: u64) -> Result<crate::transport::Response, Error> {
        if from == 0 {
            return self.get(r, url, None);
        }
        let resp = self.authed(r, "pull", |auth| {
            let mut req = Request::get(url.to_owned()).header("Range", format!("bytes={from}-"));
            if let Some(a) = auth {
                req = req.header("Authorization", a);
            }
            self.send(self.registry_key(r), req)
        })?;
        ok(resp, url)
    }

    /// GET with registry auth.
    fn get(&self, r: &Reference, url: &str, accept: Option<&str>) -> Result<crate::transport::Response, Error> {
        let resp = self.authed(r, "pull", |auth| {
            let send = || {
                let mut req = Request::get(url.to_owned());
                if let Some(a) = accept {
                    req = req.header("Accept", a);
                }
                if let Some(a) = auth {
                    req = req.header("Authorization", a);
                }
                self.send(self.registry_key(r), req)
            };
            match send() {
                Err(e) if stale(&e) => send(),
                r => r,
            }
        })?;
        ok(resp, url)
    }

    /// Makes a request with registry auth: on a 401 it answers the challenge
    /// (a bearer token for `actions` from the realm, or Basic credentials),
    /// caches the result per repository, and tries once more.
    fn authed(
        &self,
        r: &Reference,
        actions: &str,
        call: impl Fn(Option<&str>) -> Result<crate::transport::Response, Error>,
    ) -> Result<crate::transport::Response, Error> {
        let key = self.token_key(r, actions);
        let mut resp = None;
        let mut basic = false;
        for attempt in 0..2 {
            let header = Self::cached_token(&key).or_else(|| {
                self.credentials.as_ref().filter(|c| !c.registry_token.is_empty()).map(|c| format!("Bearer {}", c.registry_token))
            });
            let rsp = call(header.as_deref())?;
            // Another host that the registry redirects to asks for its own
            // login, not for the user's here: that one it does not get.
            if rsp.elsewhere {
                return Ok(rsp);
            }
            if rsp.status == 401 && basic {
                rsp.discard();
                return Err(Error::CredentialsRefused);
            }
            if rsp.status == 401 && attempt == 0 {
                let challenge = rsp.header("www-authenticate").unwrap_or_default().to_owned();
                basic = challenge.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("basic"));
                rsp.discard();
                let (answer, ttl) = self.answer(&challenge, &format!("repository:{}:{actions}", r.repository), self.registry_key(r)).map_err(|e| match e {
                    Error::Status { url, status, body } if url.is_empty() => Error::Status { url: self.api_base(r), status, body },
                    e => e,
                })?;
                if let Some(c) = without_scope(&challenge) {
                    CHALLENGES.lock().unwrap_or_else(|e| e.into_inner()).insert(self.registry_key(r).to_owned(), c);
                }
                Self::remember_token(key.clone(), answer, ttl);
                continue;
            }
            resp = Some(rsp);
            break;
        }
        resp.ok_or_else(|| Error::Status { url: self.api_base(r), status: 401, body: "unauthorized after token refresh".into() })
    }

    /// The `Authorization` header that answers a `WWW-Authenticate` challenge
    /// from `registry`, and how long it lasts.
    fn answer(&self, challenge: &str, default_scope: &str, registry: &str) -> Result<(String, Duration), Error> {
        if challenge.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("basic")) {
            let basic = self.credentials.as_ref().and_then(Credentials::basic).ok_or(Error::NoBasicCredentials)?;
            return Ok((basic, Duration::from_secs(300)));
        }
        let params = parse_challenge(challenge);
        let scope = params.get("scope").cloned().unwrap_or_else(|| default_scope.to_owned());
        let (token, ttl) = self.token(&params, Some(&scope), registry)?;
        Ok((format!("Bearer {token}"), ttl))
    }

    /// A bearer token from the challenge's realm, as the logged-in user if
    /// any, and how long it lasts.
    fn token(&self, params: &HashMap<String, String>, scope: Option<&str>, registry: &str) -> Result<(String, Duration), Error> {
        let realm = params.get("realm").ok_or_else(|| Error::Http("registry sent no token realm".into()))?;
        let service = params.get("service").map(String::as_str).unwrap_or_default();
        // The registry names the realm, so a registry (or whoever answers for
        // it) could send the credentials anywhere, in the clear: only an https
        // realm gets them, or a loopback realm for a loopback registry.
        let secure = realm_is_secure(realm, registry);
        if !secure && self.credentials.is_some() {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| eprintln!("ctrs: not sending {registry}'s credentials to its token realm {realm}: not https"));
            if scope.is_none() {
                // A login is asked whether they are right.
                return Err(Error::Certificates(format!("the registry has them checked at {realm}, over plain HTTP: they were not sent")));
            }
        }
        let creds = self.credentials.as_ref().filter(|_| secure);
        let resp = if let Some(c) = creds.filter(|c| !c.identity_token.is_empty()) {
            // An identity token is an OAuth refresh token.
            let mut form = vec![("grant_type".to_owned(), "refresh_token".to_owned()), ("refresh_token".to_owned(), c.identity_token.clone()), ("service".to_owned(), service.to_owned()), ("client_id".to_owned(), "ctrs".to_owned())];
            if let Some(s) = scope {
                form.push(("scope".to_owned(), s.to_owned()));
            }
            self.send(registry, Request { method: "POST", url: realm.clone(), headers: Vec::new(), body: Body::Form(form) })?
        } else {
            let query: Vec<(&str, &str)> = scope.into_iter().map(|s| ("scope", s)).chain((!service.is_empty()).then_some(("service", service))).chain(creds.map(|c| ("account", c.username.as_str()))).collect();
            let url = with_query(realm, &query);
            let mut req = Request::get(url);
            if let Some(c) = creds
                && let Some(b) = c.basic()
            {
                req = req.header("Authorization", b);
            }
            self.send(registry, req)?
        };
        let status = resp.status;
        if status == 401 || status == 403 {
            return Err(Error::Status { url: realm.clone(), status, body: "unauthorized: incorrect username or password".into() });
        }
        if status != 200 {
            return Err(Error::Status { url: realm.clone(), status, body: String::new() });
        }
        let t: Token = serde_json::from_slice(&resp.bytes(16 << 20)?).map_err(|e| Error::Http(e.to_string()))?;
        // The distribution spec: 60 seconds when the server does not say.
        let ttl = Duration::from_secs(t.expires_in.filter(|&s| s > 0).unwrap_or(60));
        Ok((t.token.or(t.access_token).ok_or_else(|| Error::Http("token response had no token".into()))?, ttl))
    }

    /// `docker search`, against Docker Hub's search API.
    pub fn search(&self, term: &str, limit: u32) -> Result<Vec<serde_json::Value>, Error> {
        let url = with_query("https://index.docker.io/v1/search", &[("q", term), ("n", &limit.to_string())]);
        let resp = self.transport.send(Request::get(url))?;
        let status = resp.status;
        if status != 200 {
            return Err(Error::Status { url: "https://index.docker.io/v1/search".to_owned(), status, body: String::new() });
        }
        let body: serde_json::Value = serde_json::from_slice(&resp.bytes(4 << 20)?).map_err(|e| Error::Http(e.to_string()))?;
        Ok(body["results"].as_array().cloned().unwrap_or_default())
    }

    /// A Docker Hub repository's tags, most recently pushed first:
    /// `postgres` gives `latest`, `17-alpine`, `17`… Hub's own API, since
    /// the registry's tag list is unordered and has no dates.
    pub fn hub_tags(&self, repo: &str, limit: u32) -> Result<Vec<String>, Error> {
        let repo = if repo.contains('/') { repo.to_owned() } else { format!("library/{repo}") };
        let base_url = format!("https://hub.docker.com/v2/repositories/{repo}/tags");
        let url = with_query(&base_url, &[("page_size", &limit.to_string()), ("ordering", "last_updated")]);
        let resp = self.transport.send(Request::get(url))?;
        let status = resp.status;
        if status != 200 {
            return Err(Error::Status { url: base_url, status, body: String::new() });
        }
        let body: serde_json::Value = serde_json::from_slice(&resp.bytes(4 << 20)?).map_err(|e| Error::Http(e.to_string()))?;
        Ok(body["results"].as_array().into_iter().flatten().filter_map(|t| t["name"].as_str().map(str::to_owned)).collect())
    }

    /// What the registry has under `r`, without any of its layers: moby's
    /// `DistributionInspect`, the manifest's or index's descriptor and the
    /// platforms it is for.
    pub fn describe(&self, r: &Reference) -> Result<serde_json::Value, Error> {
        if r.registry == "docker.io" {
            for mirror in self.mirrors.as_slice() {
                match self.mirror_client(mirror).describe(r) {
                    Ok(told) => return Ok(told),
                    Err(e) => eprintln!("ctrs: registry mirror {mirror} failed: {e}; trying the next endpoint"),
                }
            }
        }
        self.warm_up(r, "pull")?;
        let (bytes, media_type) = self.manifest(r, &r.reference).map_err(|e| resolve_failed(not_found(e, r), r))?;
        let digest = sha256_digest(&bytes);
        if r.is_digest() && digest != r.reference {
            return Err(Error::Manifest("manifest failed digest check".into()));
        }
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| Error::Manifest(e.to_string()))?;
        let platform = |of: &serde_json::Value| {
            let mut told = serde_json::json!({"architecture": of["architecture"].as_str().unwrap_or_default(), "os": of["os"].as_str().unwrap_or_default()});
            for key in ["os.version", "os.features", "variant"] {
                if let Some(v) = of.get(key).filter(|v| !v.is_null()) {
                    told[key] = v.clone();
                }
            }
            told
        };
        let platforms = match manifest["manifests"].as_array() {
            Some(entries) => entries.iter().map(|m| platform(&m["platform"])).collect(),
            // One platform's image says in its config which.
            None => {
                let config = manifest["config"]["digest"].as_str().unwrap_or_default();
                let read = || -> Result<serde_json::Value, Error> {
                    let bytes = self.get(r, &format!("{}/v2/{}/blobs/{config}", self.api_base(r), r.repository), None)?.bytes(crate::store::MAX_CONFIG)?;
                    serde_json::from_slice(&bytes).ok().filter(|_| sha256_digest(&bytes) == config).ok_or_else(|| Error::Manifest(format!("config {config} failed digest check")))
                };
                read().ok().filter(|c| c["os"].is_string() || c["architecture"].is_string()).iter().map(platform).collect::<Vec<_>>()
            }
        };
        Ok(serde_json::json!({
            "Descriptor": {"mediaType": manifest["mediaType"].as_str().unwrap_or(&media_type), "digest": digest, "size": bytes.len()},
            "Platforms": platforms,
        }))
    }

    /// A repository's tags from the registry itself (`/v2/<repo>/tags/list`),
    /// for registries other than Docker Hub: GitHub's, ECR's. The list has
    /// no dates, so they are put newest version first by their names, and
    /// the signature and attestation tags (`sha256-….sig`) are left out.
    pub fn tags(&self, r: &Reference, limit: usize) -> Result<Vec<String>, Error> {
        // The list comes a page at a time, in name order: all of it is read
        // (up to `TAG_PAGES` pages) before the newest can be picked out.
        const TAG_PAGES: usize = 20;
        let (mut tags, _) = self.tag_pages(r, TAG_PAGES)?;
        tags.retain(|t| !t.starts_with("sha256-"));
        tags.sort_by(|a, b| version_order(b, a));
        tags.truncate(limit);
        Ok(tags)
    }

    /// Every tag of `r`'s repository, in the order the registry lists
    /// them, for `docker pull --all-tags`. A name that is not a tag is left
    /// out, as moby leaves it. A repository the registry does not know is
    /// [`Error::NotFound`], in Docker's words.
    pub fn all_tags(&self, r: &Reference) -> Result<Vec<String>, Error> {
        if r.registry == "docker.io" {
            for mirror in self.mirrors.as_slice() {
                match self.mirror_client(mirror).all_tags(r) {
                    Ok(tags) => return Ok(tags),
                    Err(e) => eprintln!("ctrs: registry mirror {mirror} failed: {e}; trying the next endpoint"),
                }
            }
        }
        // A registry that never ends its list is refused, not followed.
        const ALL_TAG_PAGES: usize = 100;
        let name = r.short().rsplit_once(':').map(|(n, _)| n.to_owned()).unwrap_or_else(|| r.short());
        let (tags, more) = self.tag_pages(r, ALL_TAG_PAGES).map_err(|e| match e {
            Error::Status { status: 404, body, .. } => {
                let said = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v["errors"][0]["message"].as_str().map(str::to_owned));
                Error::NotFound(match said {
                    Some(m) => format!("repository {name} not found: name unknown: {m}"),
                    None => format!("repository {name} not found"),
                })
            }
            e => not_found(e, r),
        })?;
        if more {
            return Err(Error::Manifest(format!("{name} lists more than {ALL_TAG_PAGES} pages of tags")));
        }
        Ok(tags.into_iter().filter(|t| crate::reference::is_tag(t)).collect())
    }

    /// Up to `pages` pages of `r`'s tag list, and whether the registry has
    /// more. Only a next page on the same registry is followed.
    fn tag_pages(&self, r: &Reference, pages: usize) -> Result<(Vec<String>, bool), Error> {
        let base = self.api_base(r);
        let mut url = format!("{base}/v2/{}/tags/list?n=1000", r.repository);
        let mut tags: Vec<String> = Vec::new();
        for _ in 0..pages {
            let resp = self.get(r, &url, None)?;
            let next = resp.header("link").and_then(next_link).map(str::to_owned);
            let body: serde_json::Value = serde_json::from_slice(&resp.bytes(4 << 20)?).map_err(|e| Error::Http(e.to_string()))?;
            tags.extend(body["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(str::to_owned));
            match next {
                Some(n) if n.starts_with("/v2/") => url = format!("{base}{n}"),
                _ => return Ok((tags, false)),
            }
        }
        Ok((tags, true))
    }

    /// `docker login`: checks the credentials against the registry at
    /// `server` (`https://index.docker.io/v1/`, `ghcr.io`, `localhost:5000`).
    pub fn login(&self, server: &str) -> Result<(), Error> {
        let host = server.trim_start_matches("https://").trim_start_matches("http://").split('/').next().unwrap_or_default();
        let host = if host.is_empty() || host == "index.docker.io" || host == "docker.io" { "registry-1.docker.io" } else { host };
        let base = self.base_of(host).unwrap_or_else(|| format!("{}://{host}", if crate::reference::is_local(host) { "http" } else { "https" }));
        let url = format!("{base}/v2/");
        let resp = self.send(host, Request::get(url.clone()))?;
        match resp.status {
            200 => Ok(()),
            401 if !resp.elsewhere => {
                let challenge = resp.header("www-authenticate").unwrap_or_default().to_owned();
                if challenge.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("basic")) {
                    let (auth, _) = self.answer(&challenge, "", host)?;
                    let again = self.send(host, Request::get(url.clone()).header("Authorization", auth))?;
                    return match again.status {
                        200 => Ok(()),
                        status => Err(Error::LoginRefused { url, status }),
                    };
                }
                // A token for no particular repository proves the password.
                self.token(&parse_challenge(&challenge), None, host).map(|_| ())
            }
            status => Err(Error::LoginRefused { url, status }),
        }
    }

    /// Uploads `image` as `target` (`docker push`): blobs the registry
    /// lacks, then its manifests. An image kept with its root sends that
    /// root as it is stored, with every manifest it lists by digest, so the
    /// registry's digest is the image's own; when the root lists content
    /// that is not here, only the image's own platform manifest goes. Any
    /// other image gets a manifest made from its record. Returns the digest
    /// and size of what the tag names. `cancel` can stop it from another
    /// thread: the blobs that are there by then stay, the tag is as it was.
    pub fn push(&self, store: &Store, image: &Image, target: &Reference, progress: &dyn Fn(PushProgress), cancel: &Cancel) -> Result<(String, u64), Error> {
        let _on = cancel.enter();
        self.push_until(store, image, target, progress, cancel).map_err(|e| if cancel.is_cancelled() { Error::Cancelled } else { e })
    }

    fn push_until(&self, store: &Store, image: &Image, target: &Reference, progress: &dyn Fn(PushProgress), cancel: &Cancel) -> Result<(String, u64), Error> {
        let base = self.api_base(target);
        let repo = &target.repository;
        let mut note = None;
        let upload = match image.root.as_deref() {
            Some(root) => match root_upload(store, root)? {
                Some(whole) => whole,
                None => {
                    let (manifest, _) = store.root_identity(root, &image.config_digest);
                    let index = store.read_manifest(root)?;
                    let listed = index["manifests"].as_array().and_then(|m| m.iter().find(|e| e["digest"].as_str() == Some(manifest.as_str()))).cloned().unwrap_or(serde_json::Value::Null);
                    let size = std::fs::metadata(store.blob_path(root)?)?.len();
                    let original = serde_json::json!({"mediaType": crate::store::media_type(&index, None), "digest": root, "size": size});
                    note = Some(PushProgress::OnePlatform { index: original, manifest: listed });
                    root_upload(store, &manifest)?.ok_or_else(|| Error::Manifest(format!("{}'s manifest {manifest} is not complete in this engine's store", image.name)))?
                }
            },
            None => record_upload(store, image)?,
        };
        let mut blobs: Vec<&Blob> = Vec::new();
        for b in &upload.blobs {
            if !blobs.iter().any(|o| o.digest == b.digest) {
                blobs.push(b);
            }
        }
        for Blob { digest, size, layer } in blobs {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let said = |p: PushProgress| {
                if *layer {
                    progress(p);
                }
            };
            let url = format!("{base}/v2/{repo}/blobs/{digest}");
            let head = self.authed(target, "pull,push", |auth| {
                let mut req = Request { method: "HEAD", url: url.clone(), headers: Vec::new(), body: Body::Empty };
                if let Some(a) = auth {
                    req = req.header("Authorization", a);
                }
                self.send(&target.registry, req)
            })?;
            if let Some(n) = note.take() {
                progress(n);
            }
            if head.status == 200 {
                said(PushProgress::Exists { digest: digest.clone() });
                continue;
            }
            said(PushProgress::Uploading { digest: digest.clone(), size: *size });
            // Start an upload session, then send the blob in one PUT.
            let start_url = format!("{base}/v2/{repo}/blobs/uploads/");
            let started = self.authed(target, "pull,push", |auth| {
                let mut req = Request { method: "POST", url: start_url.clone(), headers: Vec::new(), body: Body::Empty };
                if let Some(a) = auth {
                    req = req.header("Authorization", a);
                }
                self.send(&target.registry, req)
            })?;
            let started = ok(started, &start_url)?;
            let location = started.header("location").unwrap_or_default().to_owned();
            let location = if location.starts_with('/') { format!("{base}{location}") } else { location };
            let put_url = format!("{location}{}digest={digest}", if location.contains('?') { '&' } else { '?' });
            let path = store.blob_path(digest)?;
            let send = |auth: Option<&str>| {
                let mut req = Request { method: "PUT", url: put_url.clone(), headers: vec![("Content-Length".to_owned(), size.to_string())], body: Body::File { path: path.clone(), content_type: Some("application/octet-stream") } };
                if let Some(a) = auth {
                    req = req.header("Authorization", a);
                }
                self.send(&target.registry, req)
            };
            // The registry names where to upload: another host does not get
            // the user's login, as in Docker, nor does the registry itself
            // over plain HTTP if it was asked over HTTPS.
            let put = if same_origin(&location, &base) { self.authed(target, "pull,push", send)? } else { send(None)? };
            ok(put, &put_url)?;
            said(PushProgress::Pushed { digest: digest.clone() });
        }
        let mut named = None;
        for (i, m) in upload.manifests.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let digest = sha256_digest(&m.bytes);
            let last = i + 1 == upload.manifests.len();
            let reference = if last { target.reference.as_str() } else { digest.as_str() };
            let url = format!("{base}/v2/{repo}/manifests/{reference}");
            let put = self.authed(target, "pull,push", |auth| {
                let mut req = Request { method: "PUT", url: url.clone(), headers: vec![("Content-Type".to_owned(), m.media_type.clone())], body: Body::Bytes(m.bytes.clone()) };
                if let Some(a) = auth {
                    req = req.header("Authorization", a);
                }
                self.send(&target.registry, req)
            })?;
            ok(put, &url)?;
            named = Some((digest, m.bytes.len() as u64));
        }
        named.ok_or_else(|| Error::Manifest("nothing to push".into()))
    }
}

fn keep_manifest(lease: &crate::store::Lease, digest: &str, bytes: &[u8]) -> io::Result<()> {
    if lease.has(digest) {
        return Ok(());
    }
    let mut blob = lease.blob_writer(digest)?;
    blob.write_all(bytes)?;
    blob.finish().map(drop)
}

/// What a push sends: blobs first, then manifests in order, the last under
/// the tag and the others by digest.
struct Upload {
    blobs: Vec<Blob>,
    manifests: Vec<PushedManifest>,
}

struct Blob {
    digest: String,
    size: u64,
    /// A layer, not a config.
    layer: bool,
}

struct PushedManifest {
    media_type: String,
    bytes: Vec<u8>,
}

/// A manifest made from an image record, for an image with no root.
fn record_upload(store: &Store, image: &Image) -> Result<Upload, Error> {
    let config_size = std::fs::metadata(store.blob_path(&image.config_digest)?)?.len();
    let blobs = image
        .layers
        .iter()
        .map(|l| Blob { digest: l.digest.clone(), size: l.size, layer: true })
        .chain(std::iter::once(Blob { digest: image.config_digest.clone(), size: config_size, layer: false }))
        .collect();
    let bytes = record_manifest(store, image)?;
    Ok(Upload { blobs, manifests: vec![PushedManifest { media_type: OCI_MANIFEST.to_owned(), bytes }] })
}

/// The OCI manifest `docker push` sends for an image with no root, made
/// from its record: the only manifest ctrs has for a commit or an import.
pub fn record_manifest(store: &Store, image: &Image) -> io::Result<Vec<u8>> {
    let config_size = std::fs::metadata(store.blob_path(&image.config_digest)?)?.len();
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": image.config_digest, "size": config_size},
        "layers": image.layers.iter().map(|l| serde_json::json!({"mediaType": oci_layer_type(&l.media_type), "digest": l.digest, "size": l.size})).collect::<Vec<_>>(),
    });
    serde_json::to_vec(&manifest).map_err(io::Error::other)
}

/// `root` as stored, after every manifest it lists and their blobs; None
/// if any of them is not in the store, since an index pushed without its
/// children would name content the registry does not have.
fn root_upload(store: &Store, root: &str) -> Result<Option<Upload>, Error> {
    let mut upload = Upload { blobs: Vec::new(), manifests: Vec::new() };
    Ok(add_manifest(store, root, None, &mut upload, 0)?.then_some(upload))
}

/// Adds `digest` and all it reaches to `upload`, children first; false if
/// some of it is not in the store.
fn add_manifest(store: &Store, digest: &str, listed_as: Option<&str>, upload: &mut Upload, depth: usize) -> Result<bool, Error> {
    let path = store.blob_path(digest)?;
    if !path.is_file() {
        return Ok(false);
    }
    if depth > 2 {
        return Err(Error::Manifest(format!("index {digest} nests indexes more than two deep")));
    }
    let bytes = std::fs::read(&path)?;
    let m: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| Error::Manifest(format!("{digest}: {e}")))?;
    if let Some(entries) = m["manifests"].as_array() {
        for e in entries {
            let child = e["digest"].as_str().ok_or_else(|| Error::Manifest(format!("index {digest}: an entry without a digest")))?;
            if !add_manifest(store, child, e["mediaType"].as_str(), upload, depth + 1)? {
                return Ok(false);
            }
        }
    }
    let config = std::iter::once((&m["config"], false));
    for (b, layer) in config.chain(m["layers"].as_array().into_iter().flatten().map(|l| (l, true))).filter(|(b, _)| !b.is_null()) {
        let (Some(d), Some(size)) = (b["digest"].as_str(), b["size"].as_u64()) else {
            return Err(Error::Manifest(format!("manifest {digest}: a blob without digest and size")));
        };
        if !store.has_blob(d, size) {
            return Ok(false);
        }
        upload.blobs.push(Blob { digest: d.to_owned(), size, layer });
    }
    let media_type = crate::store::media_type(&m, listed_as);
    upload.manifests.push(PushedManifest { media_type, bytes });
    Ok(true)
}

/// Parses `Bearer realm="…",service="…",scope="…"`.
fn parse_challenge(header: &str) -> HashMap<String, String> {
    let rest = header.strip_prefix("Bearer ").unwrap_or(header);
    let mut out = HashMap::new();
    let mut s = rest;
    while let Some(eq) = s.find('=') {
        let key = s[..eq].trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let after = &s[eq + 1..];
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            match quoted.find('"') {
                Some(end) => (&quoted[..end], &quoted[end + 1..]),
                None => (quoted, ""),
            }
        } else {
            match after.find(',') {
                Some(end) => (&after[..end], &after[end..]),
                None => (after, ""),
            }
        };
        out.insert(key, value.to_owned());
        s = next;
    }
    out
}

#[derive(Deserialize)]
struct Token {
    token: Option<String>,
    access_token: Option<String>,
    expires_in: Option<u64>,
}

/// Either an index (has `manifests`) or an image manifest (has `config` and `layers`).
#[derive(Deserialize)]
struct Manifest {
    manifests: Option<Vec<IndexEntry>>,
    config: Option<Descriptor>,
    layers: Option<Vec<Descriptor>>,
}

/// The referrers index a registry lists for a manifest.
#[derive(Deserialize)]
struct Referrers {
    #[serde(default)]
    manifests: Vec<Referrer>,
}

#[derive(Deserialize)]
struct Referrer {
    digest: String,
    #[serde(rename = "mediaType", default)]
    media_type: String,
    #[serde(rename = "artifactType", default)]
    artifact_type: String,
}

#[derive(Deserialize)]
struct IndexEntry {
    digest: String,
    platform: Option<PlatformJson>,
    #[serde(default)]
    annotations: HashMap<String, String>,
}

impl IndexEntry {
    fn attests(&self, manifest: &str) -> bool {
        use crate::store::{ATTESTATION, REFERENCE_DIGEST, REFERENCE_TYPE};
        self.annotations.get(REFERENCE_TYPE).is_some_and(|t| t == ATTESTATION) && self.annotations.get(REFERENCE_DIGEST).is_some_and(|d| d == manifest)
    }
}

#[derive(Deserialize)]
struct PlatformJson {
    os: String,
    architecture: String,
    #[serde(default)]
    variant: String,
}

#[derive(Deserialize)]
struct Descriptor {
    #[serde(rename = "mediaType", default)]
    media_type: String,
    digest: String,
    size: u64,
}

/// The config must name the platform the manifest selected (or the host,
/// for the fallback entry): os and architecture are required; a mismatch
/// or an absence fails the pull before any record is published.
fn verify_config_against(cfg: &ImageConfig, platform: &Platform) -> Result<(), Error> {
    match (cfg.os.as_deref(), cfg.architecture.as_deref()) {
        (Some(os), Some(architecture)) if os == platform.os && architecture == platform.architecture => Ok(()),
        (Some(os), Some(architecture)) => Err(Error::Manifest(format!("image config is {os}/{architecture}, the manifest selection is {platform}"))),
        _ => Err(Error::Manifest("image config is missing os or architecture".into())),
    }
}

#[derive(Deserialize)]
struct ImageConfig {
    created: Option<String>,
    config: Option<ContainerConfig>,
    os: Option<String>,
    architecture: Option<String>,
}

#[derive(Deserialize, Default)]
struct ContainerConfig {
    #[serde(rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(rename = "Entrypoint")]
    entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd")]
    cmd: Option<Vec<String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "User")]
    user: Option<String>,
}

/// A registry answers a name that doesn't exist with 401 (Docker Hub hides
/// private repositories that way) and a missing tag with 404. Say it as
/// Docker's containerd store says it when it resolves `r`, not as the raw
/// registry reply; a wrong token password stays as it is.
fn not_found(e: Error, r: &Reference) -> Error {
    let unresolved = |why: String| format!("failed to resolve reference {:?}: {why}", r.full());
    match e {
        Error::Status { status: 401 | 403, ref body, .. } if !body.contains("incorrect username or password") => {
            let short = r.short();
            let repo = short.rsplit_once(if r.is_digest() { '@' } else { ':' }).map_or(short.as_str(), |(n, _)| n);
            Error::NotFound(format!("pull access denied for {repo}, repository does not exist or may require 'docker login'"))
        }
        Error::Status { status: 404, .. } => Error::NotFound(unresolved(format!("{}: not found", r.full()))),
        Error::NoBasicCredentials => Error::Unresolved(unresolved(format!("pull access denied, repository does not exist or may require authorization: {e}"))),
        Error::CredentialsRefused => Error::Unresolved(format!(
            "unknown: {}",
            unresolved(format!("unexpected status from HEAD request to {}/v2/{}/manifests/{}: 401 Unauthorized", r.api_base(), r.repository, r.reference))
        )),
        e => e,
    }
}

/// moby's chain for the pull that never reached the registry: containerd's
/// client names the reference it could not resolve (`client/pull.go`), so
/// the resolve's own words follow it.
fn resolve_failed(e: Error, r: &Reference) -> Error {
    match e {
        Error::Unreachable(chain) | Error::TurnedAway(chain) => Error::Unresolved(format!("failed to resolve reference {:?}: {chain}", r.full())),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn platform_aliases_normalize() {
        for (given, want) in [
            ("linux/amd64", Platform { os: "linux".into(), architecture: "amd64".into() }),
            ("linux/x86_64", Platform { os: "linux".into(), architecture: "amd64".into() }),
            ("linux/x86-64", Platform { os: "linux".into(), architecture: "amd64".into() }),
            ("linux/intel", Platform { os: "linux".into(), architecture: "amd64".into() }),
            ("linux/aarch64", Platform { os: "linux".into(), architecture: "arm64".into() }),
            ("linux/arm64", Platform { os: "linux".into(), architecture: "arm64".into() }),
            ("linux/arm64/v8", Platform { os: "linux".into(), architecture: "arm64".into() }),
            ("linux/aarch64/v8", Platform { os: "linux".into(), architecture: "arm64".into() }),
            ("linux/386", Platform { os: "linux".into(), architecture: "386".into() }),
            ("linux/i386", Platform { os: "linux".into(), architecture: "386".into() }),
            ("linux/i686", Platform { os: "linux".into(), architecture: "386".into() }),
            ("amd64", Platform { os: "linux".into(), architecture: "amd64".into() }),
            ("arm64", Platform { os: "linux".into(), architecture: "arm64".into() }),
            ("X86_64", Platform { os: "linux".into(), architecture: "amd64".into() }),
            ("LINUX/Arm64/V8", Platform { os: "linux".into(), architecture: "arm64".into() }),
            (" linux/arm64 ", Platform { os: "linux".into(), architecture: "arm64".into() }),
            ("linux/s390x", Platform { os: "linux".into(), architecture: "s390x".into() }),
            ("linux/ppc64le", Platform { os: "linux".into(), architecture: "ppc64le".into() }),
            ("linux/riscv64", Platform { os: "linux".into(), architecture: "riscv64".into() }),
            ("linux/banana", Platform { os: "linux".into(), architecture: "banana".into() }),
        ] {
            assert_eq!(Platform::parse(given), Some(want), "{given}");
        }
    }

    #[test]
    fn platform_refusals() {
        for given in [
            "",
            " ",
            "linux/",
            "linux//arm64",
            "/arm64",
            "linux/arm/v7",
            "linux/arm64/v9",
            "linux/arm64/",
            "linux/amd64/v4",
            "linux/amd64/x86-64",
            "linux/arm64/extra/v8",
            "windows/amd64",
            "darwin/arm64",
            "bsd/amd64",
            "banana",
            "linux/armhf",
            "linux/s390x/v1",
            "linux/ba!nana",
            "arch64",
        ] {
            assert_eq!(Platform::parse(given), None, "{given}");
        }
    }

    #[test]
    fn architecture_aliases_normalize_or_pass_foreign() {
        assert_eq!(normalize_arch("x86_64").as_deref(), Some("amd64"));
        assert_eq!(normalize_arch("x86-64").as_deref(), Some("amd64"));
        assert_eq!(normalize_arch("aarch64").as_deref(), Some("arm64"));
        assert_eq!(normalize_arch("ARM64").as_deref(), Some("arm64"));
        assert_eq!(normalize_arch("ppc64le").as_deref(), Some("ppc64le"));
        assert_eq!(normalize_arch("s390x").as_deref(), Some("s390x"));
        assert_eq!(normalize_arch("riscv64").as_deref(), Some("riscv64"));
        assert_eq!(normalize_arch(""), None);
        assert_eq!(normalize_arch("   "), None);
        assert_eq!(normalize_arch("arm_64!!!"), None);
    }

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("ctrs-{tag}-{}-{seq}", std::process::id()))
    }

    /// The whole chain a pull shows: containerd's client names the
    /// reference it could not resolve (client/pull.go).
    #[test]
    fn a_pull_that_cannot_be_resolved_names_the_reference_and_the_request() {
        let r = Reference::parse("docker.io/library/app:latest").unwrap();
        let e = Error::Unreachable(r#"failed to do request: Head "https://192.0.2.1/v2/library/app/manifests/latest": dial tcp 192.0.2.1:443: connect: connection refused"#.into());
        assert_eq!(
            resolve_failed(e, &r).to_string(),
            r#"failed to resolve reference "docker.io/library/app:latest": failed to do request: Head "https://192.0.2.1/v2/library/app/manifests/latest": dial tcp 192.0.2.1:443: connect: connection refused"#
        );
        // Every other failure keeps its own words.
        assert_eq!(resolve_failed(Error::Cancelled, &r).to_string(), "pull cancelled");
    }

    #[test]
    fn a_missing_image_reads_as_docker_says_it() {
        let r = Reference::parse("gall").unwrap();
        let denied = Error::Status { url: "https://registry-1.docker.io/v2/library/gall/manifests/latest".into(), status: 401, body: r#"{"errors":[{"code":"UNAUTHORIZED"}]}"#.into() };
        assert_eq!(not_found(denied, &r).to_string(), "pull access denied for gall, repository does not exist or may require 'docker login'");
        let tag = Reference::parse("alpine:nope").unwrap();
        assert_eq!(not_found(Error::Status { url: String::new(), status: 404, body: String::new() }, &tag).to_string(), "failed to resolve reference \"docker.io/library/alpine:nope\": docker.io/library/alpine:nope: not found");
        let local = Reference::parse("localhost:5000/cs/app:1").unwrap();
        assert_eq!(
            not_found(Error::NoBasicCredentials, &local).to_string(),
            "failed to resolve reference \"localhost:5000/cs/app:1\": pull access denied, repository does not exist or may require authorization: authorization failed: no basic auth credentials"
        );
        assert_eq!(
            not_found(Error::CredentialsRefused, &local).to_string(),
            "unknown: failed to resolve reference \"localhost:5000/cs/app:1\": unexpected status from HEAD request to http://localhost:5000/v2/cs/app/manifests/1: 401 Unauthorized"
        );
        let wrong = Error::Status { url: String::new(), status: 401, body: "unauthorized: incorrect username or password".into() };
        assert!(matches!(not_found(wrong, &r), Error::Status { status: 401, .. }));
        assert!(matches!(not_found(Error::Status { url: String::new(), status: 500, body: String::new() }, &r), Error::Status { status: 500, .. }));
    }

    #[test]
    fn parses_docker_hub_challenge() {
        let p = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
        );
        assert_eq!(p["realm"], "https://auth.docker.io/token");
        assert_eq!(p["service"], "registry.docker.io");
        assert_eq!(p["scope"], "repository:library/alpine:pull");
    }

    #[test]
    fn a_remembered_challenge_drops_the_scope() {
        let hub = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#;
        assert_eq!(without_scope(hub).as_deref(), Some(DOCKER_HUB_CHALLENGE));
        assert_eq!(without_scope(r#"bearer realm="https://ghcr.io/token""#).as_deref(), Some(r#"Bearer realm="https://ghcr.io/token""#));
        assert_eq!(without_scope(r#"Basic realm="registry""#), None);
        assert_eq!(without_scope(r#"Bearer service="x""#), None);
    }

    #[test]
    fn tokens_are_used_a_little_less_long_than_they_last() {
        assert_eq!(token_lifetime(Duration::from_secs(300)), Duration::from_secs(270));
        assert_eq!(token_lifetime(Duration::from_secs(60)), Duration::from_secs(54));
        // A hostile expires_in is clamped, and remembering it cannot panic.
        assert_eq!(token_lifetime(Duration::from_secs(u64::MAX)), Duration::from_secs(3240));
        assert_eq!(token_lifetime(Duration::MAX), Duration::from_secs(3240));
        Client::remember_token("sec-test".into(), "Bearer x".into(), Duration::from_secs(u64::MAX));
        assert!(TOKENS.lock().unwrap().get("sec-test").is_some_and(|(_, until)| *until <= Instant::now() + MAX_TOKEN_TTL));
        let t: Token = serde_json::from_str(r#"{"token":"a","expires_in":300,"issued_at":"2026-10-30T06:00:00Z"}"#).unwrap();
        assert_eq!(t.expires_in, Some(300));
    }

    #[test]
    fn tokens_are_kept_apart_by_who_asked() {
        let r = Reference::parse("alpine").unwrap();
        let anon = Client::new();
        let alice = Client::new().with_credentials(Some(Credentials { username: "alice".into(), password: "a".into(), ..Default::default() }));
        let other = Client::new().with_credentials(Some(Credentials { username: "alice".into(), password: "b".into(), ..Default::default() }));
        let keys = [anon.token_key(&r, "pull"), alice.token_key(&r, "pull"), other.token_key(&r, "pull"), alice.token_key(&r, "pull,push")];
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert!(!alice.token_key(&r, "pull").contains("alice"), "the key holds a fingerprint, not the name");
        assert_eq!(anon.token_key(&r, "pull"), Client::new().token_key(&r, "pull"));
        // Cached manifests too: one fetched with credentials is not an
        // anonymous pull's, nor another account's.
        let d = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        assert_ne!(anon.manifest_key(&r, d), alice.manifest_key(&r, d));
        assert_ne!(alice.manifest_key(&r, d), other.manifest_key(&r, d));
        assert_eq!(anon.manifest_key(&r, d), Client::new().manifest_key(&r, d));
        assert_ne!(anon.manifest_key(&r, d), anon.manifest_key(&Reference::parse("busybox").unwrap(), d));
    }

    #[test]
    fn token_cache_expires() {
        let key = "test.invalid/expiring pull -".to_owned();
        Client::remember_token(key.clone(), "Bearer a".into(), Duration::from_secs(60));
        assert_eq!(Client::cached_token(&key).as_deref(), Some("Bearer a"));
        Client::remember_token(key.clone(), "Bearer b".into(), Duration::ZERO);
        assert_eq!(Client::cached_token(&key), None);
    }

    #[test]
    fn manifest_cache_keeps_only_what_the_digest_names() {
        let mut c = ManifestCache::default();
        let body = br#"{"schemaVersion":2}"#;
        let digest = sha256_digest(body);
        let key = format!("docker.io/library/alpine@{digest}");
        c.put(&key, &digest, b"something else", OCI_MANIFEST);
        assert!(c.get(&key).is_none());
        c.put(&key, &digest, body, OCI_MANIFEST);
        assert_eq!(c.get(&key), Some((body.to_vec(), OCI_MANIFEST.to_owned())));
        assert!(c.get(&format!("docker.io/library/other@{digest}")).is_none());
        c.put(&key, &digest, body, OCI_MANIFEST);
        assert_eq!(c.bytes, body.len());
        // Over the limit, it starts again rather than growing.
        let big = vec![b' '; ManifestCache::MAX_BYTES - 4];
        let big_digest = sha256_digest(&big);
        c.put(&big_digest, &big_digest, &big, OCI_MANIFEST);
        assert!(c.get(&key).is_none());
        assert_eq!(c.bytes, big.len());
    }

    #[test]
    fn credentials_only_use_https_or_a_loopback_realm() {
        assert!(realm_is_secure("https://auth.example.com/token", "registry.example.com"));
        assert!(realm_is_secure("http://127.0.0.1:5000/token", "localhost:5000"));
        assert!(realm_is_secure("http://[::1]:5000/token", "localhost:5000"));
        for (realm, registry) in [
            ("http://auth.example.com/token", "registry.example.com"),
            ("http://auth.example.com/token", "localhost:5000"),
            ("http://127.evil.com/token", "127.evil.com"),
            ("http://192.168.1.10/token", "localhost:5000"),
        ] {
            assert!(!realm_is_secure(realm, registry), "{realm} for {registry}");
        }
    }

    /// A registry on loopback serving one blob: `answer` gets each request's
    /// `Range` start (0 without one) and the connection, and writes the reply.
    fn blob_server(answer: impl Fn(u64, &mut std::net::TcpStream) + Send + Sync + 'static) -> (String, std::thread::JoinHandle<Vec<u64>>) {
        let answer = std::sync::Arc::new(answer);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let served = std::thread::spawn(move || {
            let mut seen = Vec::new();
            listener.set_nonblocking(true).unwrap();
            let end = Instant::now() + Duration::from_secs(20);
            while Instant::now() < end {
                let Ok((mut c, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                c.set_nonblocking(false).unwrap();
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && c.read(&mut b).unwrap_or(0) == 1 {
                    head.push(b[0]);
                }
                let head = String::from_utf8_lossy(&head).to_lowercase();
                if head.starts_with("quit") || head.is_empty() {
                    break;
                }
                let from = head.lines().find_map(|l| l.strip_prefix("range: bytes=")).and_then(|r| r.trim_end_matches('-').parse().ok()).unwrap_or(0);
                seen.push(from);
                // Each on its own, so a stalled answer does not hold up the next.
                let answer = answer.clone();
                std::thread::spawn(move || answer(from, &mut c));
            }
            seen
        });
        (host, served)
    }

    fn quit(host: &str) {
        let _ = std::net::TcpStream::connect(host).and_then(|mut c| c.write_all(b"QUIT\r\n\r\n"));
    }

    fn test_client() -> Client {
        Client { transport: Transport::test_h12tiny(Duration::from_millis(300)), own: Mutex::default(), schemes: Mutex::default(), credentials: None, mirrors: RegistryMirrors::default(), endpoint: None }
    }

    fn blob() -> (Vec<u8>, String) {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let digest = sha256_digest(&data);
        (data, digest)
    }

    fn stalled_resume_case(client: Client) {
        let (data, digest) = blob();
        let half = data.len() / 2;
        let body = data.clone();
        let (host, served) = blob_server(move |from, c| {
            if from == 0 {
                // Half the blob, then silence with the connection open.
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = c.write_all(&body[..half]);
                std::thread::sleep(Duration::from_secs(2));
            } else {
                let rest = &body[from as usize..];
                let _ = write!(c, "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{}\r\n\r\n", rest.len(), body.len() - 1, body.len());
                let _ = c.write_all(rest);
            }
        });
        let root = tmp_root("stall");
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let r = Reference::parse(&format!("{host}/test/blob:1")).unwrap();
        let started = Instant::now();
        let got = client.download(&lease, &r, &digest, &|_| {}).unwrap();
        assert_eq!(got, data.len() as u64);
        assert!(store.has_blob(&digest, data.len() as u64));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        quit(&host);
        assert_eq!(served.join().unwrap(), [0, half as u64]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stalled_blob_resumes_where_it_stopped() {
        stalled_resume_case(test_client());
    }

    fn no_range_case(client: Client) {
        let (data, digest) = blob();
        let body = data.clone();
        let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (host, served) = blob_server(move |_, c| {
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            // The first connection drops a third of the way in.
            if tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                let _ = c.write_all(&body[..body.len() / 3]);
                let _ = c.shutdown(std::net::Shutdown::Both);
            } else {
                let _ = c.write_all(&body);
            }
        });
        let root = tmp_root("norange");
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let r = Reference::parse(&format!("{host}/test/blob:1")).unwrap();
        assert_eq!(client.download(&lease, &r, &digest, &|_| {}).unwrap(), data.len() as u64);
        assert!(store.has_blob(&digest, data.len() as u64));
        quit(&host);
        let seen = served.join().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_server_without_ranges_sends_the_blob_again() {
        no_range_case(test_client());
    }

    /// What a sink saw: its bytes, and whether it heard the blob verified.
    #[derive(Clone, Default)]
    struct Seen(std::sync::Arc<Mutex<(Vec<u8>, bool)>>);

    impl LayerSink for Seen {
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().0.extend_from_slice(bytes);
            Ok(())
        }
        fn verified(self: Box<Self>) {
            self.0.lock().unwrap().1 = true;
        }
    }

    fn teed_download(serve: impl Fn(u64, &mut std::net::TcpStream) + Send + Sync + 'static, digest: &str) -> (Result<u64, Error>, Seen) {
        let (host, served) = blob_server(serve);
        let root = tmp_root("tee");
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let r = Reference::parse(&format!("{host}/test/blob:1")).unwrap();
        let seen = Seen::default();
        let got = test_client().download_with(&lease, &r, digest, u64::MAX, &|_| {}, Some(Box::new(seen.clone())), &Cancel::new());
        quit(&host);
        served.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        (got, seen)
    }

    /// A layer's sink gets the blob in order across a resumed download and
    /// hears it verified; one whose download started over, or whose blob
    /// failed its digest, never does.
    #[test]
    fn a_sink_hears_verified_only_for_the_whole_blob_it_was_sent() {
        let (data, digest) = blob();
        let half = data.len() / 2;
        let body = data.clone();
        let (got, seen) = teed_download(
            move |from, c| {
                if from == 0 {
                    let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    let _ = c.write_all(&body[..half]);
                    let _ = c.shutdown(std::net::Shutdown::Both);
                } else {
                    let rest = &body[from as usize..];
                    let _ = write!(c, "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{}\r\n\r\n", rest.len(), body.len() - 1, body.len());
                    let _ = c.write_all(rest);
                }
            },
            &digest,
        );
        assert_eq!(got.unwrap(), data.len() as u64);
        assert_eq!(*seen.0.lock().unwrap(), (data.clone(), true), "resumed: every byte once, in order, then verified");

        let body = data.clone();
        let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (got, seen) = teed_download(
            move |_, c| {
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                if tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    let _ = c.write_all(&body[..body.len() / 3]);
                    let _ = c.shutdown(std::net::Shutdown::Both);
                } else {
                    let _ = c.write_all(&body);
                }
            },
            &digest,
        );
        assert_eq!(got.unwrap(), data.len() as u64);
        assert!(!seen.0.lock().unwrap().1, "a download that started over is not the sink's");

        let body = data.clone();
        let (got, seen) = teed_download(
            move |_, c| {
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = c.write_all(&body);
            },
            &sha256_digest(b"another blob"),
        );
        assert!(got.is_err());
        assert!(!seen.0.lock().unwrap().1, "a blob that failed its digest is never verified");
    }

    fn never_arrives_case(client: Client) {
        let (_, digest) = blob();
        let (host, served) = blob_server(|_, c| {
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n");
            std::thread::sleep(Duration::from_millis(400));
        });
        let root = tmp_root("dead");
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let r = Reference::parse(&format!("{host}/test/blob:1")).unwrap();
        assert!(client.download(&lease, &r, &digest, &|_| {}).is_err());
        quit(&host);
        assert_eq!(served.join().unwrap().len(), BLOB_TRIES as usize);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_blob_that_never_arrives_gives_up() {
        never_arrives_case(test_client());
    }

    #[test]
    fn a_cancelled_download_closes_a_stalled_body_and_removes_the_partial_blob() {
        let client = Client::new();
        let data = vec![0x5a; 1024 * 1024];
        let digest = sha256_digest(&data);
        let body = data.clone();
        let (closed_tx, closed_rx) = std::sync::mpsc::sync_channel(1);
        let (host, served) = blob_server(move |_, c| {
            write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
            c.write_all(&body[..body.len() / 2]).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            closed_tx.send(c.read(&mut [0])).unwrap();
        });
        let root = tmp_root("cancel");
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let r = Reference::parse(&format!("{host}/test/blob:1")).unwrap();
        let cancel = Cancel::new();
        let result = {
            let _on = cancel.enter();
            client.download_with(&lease, &r, &digest, u64::MAX, &|_| cancel.cancel(), None, &cancel)
        };
        let peer_closed = closed_rx.recv_timeout(Duration::from_secs(1));
        quit(&host);
        let requests = served.join().unwrap();
        let has_blob = store.has_blob(&digest, data.len() as u64);
        let partial_files = std::fs::read_dir(root.join("tmp")).unwrap().count();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert!(matches!(peer_closed, Ok(Ok(0))), "{peer_closed:?}");
        assert!(!has_blob);
        assert_eq!(partial_files, 0);
        assert_eq!(requests, [0]);
    }

    #[test]
    fn the_next_page_of_tags_comes_from_the_link_header() {
        assert_eq!(next_link(r#"</v2/o/r/tags/list?last=1.9&n=1000>; rel="next""#), Some("/v2/o/r/tags/list?last=1.9&n=1000"));
        assert_eq!(next_link(r#"<https://elsewhere.example/x>; rel="prev""#), None);
    }

    #[test]
    fn registry_tags_are_newest_version_first() {
        let mut tags = ["1.9", "1.10", "1.2-rc1", "latest", "1.2", "1.2.1", "main"].map(String::from).to_vec();
        tags.sort_by(|a, b| version_order(b, a));
        assert_eq!(tags, ["1.10", "1.9", "1.2.1", "1.2", "1.2-rc1", "main", "latest"]);
    }

    #[test]
    fn transient_failures_are_the_network_and_5xx() {
        assert!(transient(&Error::Http("h12tiny Timeout: recv body".to_string())));
        assert!(transient(&Error::Io(io::ErrorKind::ConnectionReset.into())));
        assert!(transient(&Error::Status { url: String::new(), status: 503, body: String::new() }));
        assert!(!transient(&Error::Status { url: String::new(), status: 404, body: String::new() }));
        assert!(!transient(&Error::Io(io::Error::new(io::ErrorKind::InvalidData, "digest mismatch"))));
    }

    // --- Pull, against a loopback registry --------------------------------

    /// A registry on loopback serving fixed routes by path; entries are
    /// (path, content-type, body). Unknown paths answer 404 like a registry.
    fn registry_stub(routes: Vec<(String, &'static str, Vec<u8>)>) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let routes: std::sync::Arc<Vec<(String, &'static str, Vec<u8>)>> = std::sync::Arc::new(routes);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let end = Instant::now() + Duration::from_secs(20);
            while Instant::now() < end {
                let Ok((mut c, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                c.set_nonblocking(false).unwrap();
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && c.read(&mut b).unwrap_or(0) == 1 {
                    head.push(b[0]);
                }
                let head = String::from_utf8_lossy(&head).to_lowercase();
                if head.starts_with("quit") || head.is_empty() {
                    break;
                }
                let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_owned();
                let found = routes.iter().find(|(p, _, _)| *p == path);
                match found {
                    Some((_, content_type, body)) => {
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n", body.len());
                        let _ = c.write_all(head.as_bytes());
                        let _ = c.write_all(body);
                    }
                    None => {
                        let body = b"{\"errors\":[{\"code\":\"MANIFEST_UNKNOWN\"}]}";
                        let head = format!("HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
                        let _ = c.write_all(head.as_bytes());
                        let _ = c.write_all(body);
                    }
                }
            }
        });
        (host, server)
    }

    fn digest_of(body: &[u8]) -> String {
        sha256_digest(body)
    }

    #[test]
    fn every_tag_comes_in_the_registrys_order() {
        let list = br#"{"name":"test/repo","tags":["latest","v1","sha256-abc.sig","../x","1.0"]}"#.to_vec();
        let (host, server) = registry_stub(vec![("/v2/test/repo/tags/list?n=1000".to_owned(), "application/json", list)]);
        let client = test_client();
        let tags = client.all_tags(&Reference::parse(&format!("{host}/test/repo")).unwrap());
        let missing = client.all_tags(&Reference::parse(&format!("{host}/test/missing")).unwrap());
        quit(&host);
        let _ = server.join();
        assert_eq!(tags.unwrap(), ["latest", "v1", "sha256-abc.sig", "1.0"]);
        assert_eq!(missing.unwrap_err().to_string(), format!("repository {host}/test/missing not found"));
    }

    fn pull_case(platform: &str, routes: Vec<(String, &'static str, Vec<u8>)>, expect_err: Option<&str>) {
        let root = tmp_root("pull-case");
        let store = Store::open(&root).unwrap();
        let (host, server) = registry_stub(routes);
        let client = test_client();
        let reference = Reference::parse(&format!("{host}/test/repo:latest")).unwrap();
        let result = client.pull(&store, &reference, &Platform::parse(platform).unwrap(), &|_| {});
        match (result, expect_err) {
            (Ok(_), None) => assert!(store.find(&format!("{host}/test/repo:latest")).unwrap().is_some(), "record published"),
            (Err(e), Some(want)) => {
                let text = e.to_string();
                assert!(text.contains(want), "want {want:?} in {text:?}");
                assert!(store.find(&format!("{host}/test/repo:latest")).unwrap().is_none(), "no record on failure");
            }
            (Ok(_), Some(want)) => panic!("expected failure containing {want:?}, got Ok"),
            (Err(e), None) => panic!("expected success, got {e}"),
        }
        quit(&host);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn image_routes(config_os: &str, config_arch: Option<&str>, arch_entry: Option<&str>) -> Vec<(String, &'static str, Vec<u8>)> {
        let layer = b"layer-bytes".to_vec();
        let layer_digest = digest_of(&layer);
        let cfg = match config_arch {
            Some(arch) => serde_json::to_vec(&json!({"os": config_os, "architecture": arch, "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}})).unwrap(),
            None => serde_json::to_vec(&json!({"os": config_os, "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}})).unwrap(),
        };
        let cfg_digest = digest_of(&cfg);
        let manifest = json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cfg_digest, "size": cfg.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer.len()}],
        });
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let manifest_digest = digest_of(&manifest_bytes);
        let mut routes = vec![
            ("/v2/test/repo/manifests/latest".to_owned(), "application/vnd.docker.distribution.manifest.list.v2+json", vec![]),
            (format!("/v2/test/repo/manifests/{manifest_digest}"), "application/vnd.oci.image.manifest.v1+json", manifest_bytes),
            (format!("/v2/test/repo/blobs/{cfg_digest}"), "application/vnd.oci.image.config.v1+json", cfg),
            (format!("/v2/test/repo/blobs/{layer_digest}"), "application/vnd.oci.image.layer.v1.tar+gzip", layer),
        ];
        // The index names the requested entry for both platforms, pointing
        // at the same manifest — the config decides.
        let entries = match arch_entry {
            Some(arch) => serde_json::json!([
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest_digest, "size": 0, "platform": {"os": config_os, "architecture": arch}}
            ]),
            None => serde_json::json!([
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest_digest, "size": 0, "platform": {"os": config_os, "architecture": "amd64"}},
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest_digest, "size": 0, "platform": {"os": config_os, "architecture": "arm64"}}
            ]),
        };
        let index = json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": entries});
        routes[0].2 = serde_json::to_vec(&index).unwrap();
        routes
    }

    #[test]
    fn mirrors_normalize_and_remove_duplicates() {
        let values = ["http://localhost:5000", "http://localhost:5000/", "https://mirror.example/path/"];
        let parsed = RegistryMirrors::parse(&values.map(str::to_owned)).unwrap();
        assert_eq!(parsed.as_slice(), ["http://localhost:5000/", "https://mirror.example/path/"]);
        for valid in ["HTTP://example.com", "http://", "http://example.com/?", "http://example.com/#", "http://mirror-1.example.com", "http://mirror-1.example.com/", "https://mirror-1.example.com", "https://mirror-1.example.com/", "http://localhost", "https://localhost", "http://localhost:5000", "https://localhost:5000", "http://127.0.0.1", "https://127.0.0.1", "http://127.0.0.1:5000", "https://127.0.0.1:5000", "http://mirror-1.example.com/v1/", "https://mirror-1.example.com/v1/"] {
            let parsed = RegistryMirrors::parse(&[valid.to_owned()]).unwrap();
            assert_eq!(parsed.as_slice(), [format!("{}/", valid.strip_suffix('/').unwrap_or(valid))]);
        }
        for invalid in ["!invalid!://%as%", "http://example.com/%zz", "mirror-1.example.com", "localhost:5000", "ftp://example.com", "http://user:pass@example.com", "https://example.com/?q=1", "https://example.com/#part", "http://mirror-1.example.com/v1/?q=foo#frag", "https://mirror-1.example.com?q"] {
            assert!(RegistryMirrors::parse(&[invalid.to_owned()]).is_err(), "{invalid}");
        }
    }

    #[test]
    fn hub_pull_tries_mirrors_in_order_and_keeps_the_hub_name() {
        let root = tmp_root("mirror-pull");
        let store = Store::open(&root).unwrap();
        let (first, first_server) = registry_stub(vec![]);
        let routes = image_routes("linux", Some("arm64"), Some("arm64")).into_iter().map(|(path, ty, body)| (path.replace("/test/repo/", "/library/repo/"), ty, body)).collect();
        let (second, second_server) = registry_stub(routes);
        let mirrors = RegistryMirrors::parse(&[format!("http://{first}"), format!("http://{second}")]).unwrap();
        let reference = Reference::parse("repo:latest").unwrap();
        let image = test_client().with_mirrors(mirrors).pull(&store, &reference, &Platform::parse("linux/arm64").unwrap(), &|_| {}).unwrap();
        assert_eq!(image.name, "repo:latest");
        assert!(store.find("repo:latest").unwrap().is_some());
        quit(&first);
        quit(&second);
        first_server.join().unwrap();
        second_server.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pull_fails_when_config_disagrees_with_the_selection() {
        // The index's amd64 entry points at a manifest whose config says arm64.
        pull_case("linux/amd64", image_routes("linux", Some("arm64"), Some("amd64")), Some("image config is linux/arm64"));
        // No record: the previous tag record is untouched.
    }

    #[test]
    fn pull_fails_when_config_arch_is_missing() {
        pull_case("linux/arm64", image_routes("linux", None, Some("arm64")), Some("missing os or architecture"));
    }

    #[test]
    fn pull_fails_when_config_os_is_missing() {
        let layer = b"layer-bytes".to_vec();
        let layer_digest = digest_of(&layer);
        let cfg = serde_json::to_vec(&json!({"architecture": "arm64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}})).unwrap();
        let cfg_digest = digest_of(&cfg);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cfg_digest, "size": cfg.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer.len()}],
        })).unwrap();
        let manifest_digest = digest_of(&manifest);
        let routes = vec![
            ("/v2/test/repo/manifests/latest".to_owned(), "application/vnd.docker.distribution.manifest.list.v2+json", serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest_digest, "size": 0, "platform": {"os": "linux", "architecture": "arm64"}}]})).unwrap()),
            (format!("/v2/test/repo/manifests/{manifest_digest}"), "application/vnd.oci.image.manifest.v1+json", manifest),
            (format!("/v2/test/repo/blobs/{cfg_digest}"), "application/vnd.oci.image.config.v1+json", cfg),
            (format!("/v2/test/repo/blobs/{layer_digest}"), "application/vnd.oci.image.layer.v1.tar+gzip", layer),
        ];
        pull_case("linux/arm64", routes, Some("missing os or architecture"));
    }

    #[test]
    fn a_single_manifest_pull_fails_when_its_config_is_not_the_requested_platform() {
        let layer = b"layer-bytes".to_vec();
        let layer_digest = digest_of(&layer);
        let cfg = serde_json::to_vec(&json!({"os": "linux", "architecture": "amd64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}})).unwrap();
        let cfg_digest = digest_of(&cfg);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cfg_digest, "size": cfg.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer.len()}],
        })).unwrap();
        let routes = vec![
            ("/v2/test/repo/manifests/latest".to_owned(), "application/vnd.oci.image.manifest.v1+json", manifest),
            (format!("/v2/test/repo/blobs/{cfg_digest}"), "application/vnd.oci.image.config.v1+json", cfg),
            (format!("/v2/test/repo/blobs/{layer_digest}"), "application/vnd.oci.image.layer.v1.tar+gzip", layer),
        ];
        pull_case("linux/arm64", routes, Some("image config is linux/amd64"));
    }

    #[test]
    fn a_pull_by_digest_fails_when_its_config_is_not_the_requested_platform() {
        let layer = b"layer-bytes".to_vec();
        let layer_digest = digest_of(&layer);
        let cfg = serde_json::to_vec(&json!({"os": "linux", "architecture": "amd64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}})).unwrap();
        let cfg_digest = digest_of(&cfg);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cfg_digest, "size": cfg.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer.len()}],
        })).unwrap();
        let manifest_digest = digest_of(&manifest);
        let routes = vec![
            (format!("/v2/test/repo/manifests/{manifest_digest}"), "application/vnd.oci.image.manifest.v1+json", manifest.clone()),
            (format!("/v2/test/repo/blobs/{cfg_digest}"), "application/vnd.oci.image.config.v1+json", cfg),
            (format!("/v2/test/repo/blobs/{layer_digest}"), "application/vnd.oci.image.layer.v1.tar+gzip", layer),
        ];
        let root = tmp_root("pull-digest");
        let store = Store::open(&root).unwrap();
        let (host, server) = registry_stub(routes);
        let client = test_client();
        let reference = Reference::parse(&format!("{host}/test/repo@{manifest_digest}")).unwrap();
        let result = client.pull(&store, &reference, &Platform::parse("linux/arm64").unwrap(), &|_| {});
        let err = result.expect_err("digest pull must fail on disagreement");
        assert!(err.to_string().contains("image config is linux/amd64"), "{err}");
        assert!(store.find(&reference.short()).unwrap().is_none(), "no record on failure");
        quit(&host);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pull_accepts_a_matching_config_and_records_the_platform() {
        pull_case("linux/arm64", image_routes("linux", Some("arm64"), None), None);
    }

    #[test]
    fn a_name_runs_the_host_platform_of_its_root_whichever_was_pulled_last() {
        let host = Platform::host_linux();
        let other = Platform { os: "linux".into(), architecture: if host.architecture == "amd64" { "arm64" } else { "amd64" }.into() };
        let mut routes = Vec::new();
        let mut entries = Vec::new();
        let mut manifests = std::collections::HashMap::new();
        for p in [&host, &other] {
            let layer = format!("layer-{}", p.architecture).into_bytes();
            let cfg = serde_json::to_vec(&json!({"os": "linux", "architecture": p.architecture, "config": {"Cmd": ["/bin/true"]}})).unwrap();
            let m = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": digest_of(&cfg), "size": cfg.len()},
                "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": digest_of(&layer), "size": layer.len()}]})).unwrap();
            entries.push(json!({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": digest_of(&m), "size": m.len(), "platform": {"os": "linux", "architecture": p.architecture}}));
            manifests.insert(p.architecture.clone(), digest_of(&m));
            routes.push((format!("/v2/test/repo/manifests/{}", digest_of(&m)), "application/vnd.oci.image.manifest.v1+json", m));
            routes.push((format!("/v2/test/repo/blobs/{}", digest_of(&cfg)), "application/vnd.oci.image.config.v1+json", cfg));
            routes.push((format!("/v2/test/repo/blobs/{}", digest_of(&layer)), "application/vnd.oci.image.layer.v1.tar+gzip", layer));
        }
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": entries})).unwrap();
        routes.push(("/v2/test/repo/manifests/latest".to_owned(), "application/vnd.oci.image.index.v1+json", index.clone()));
        let (registry, server) = registry_stub(routes);
        let reference = Reference::parse(&format!("{registry}/test/repo:latest")).unwrap();
        for (order, recorded) in [([&host, &other], &host), ([&other, &host], &host)] {
            let dir = tmp_root("pull-host-platform");
            let store = Store::open(&dir).unwrap();
            let first = test_client().pull(&store, &reference, order[0], &|_| {}).unwrap();
            assert_eq!(store.find(&reference.short()).unwrap().as_ref(), Some(&first), "one platform: the one pulled");
            test_client().pull(&store, &reference, order[1], &|_| {}).unwrap();
            let image = store.find(&reference.short()).unwrap().expect("recorded");
            assert_eq!((image.platform.as_str(), image.digest.as_str()), (recorded.to_string().as_str(), manifests[&recorded.architecture].as_str()), "pulled {} then {}", order[0], order[1]);
            assert_eq!((image.index_digest.as_deref(), image.root.as_deref()), (Some(digest_of(&index).as_str()), Some(digest_of(&index).as_str())));
            let theirs = store.platform_image(&image, &other).unwrap().expect("the other platform stays");
            assert_eq!(theirs.digest, manifests[&other.architecture]);
            let _ = std::fs::remove_dir_all(&dir);
        }
        quit(&registry);
        let _ = server.join();
    }

    /// An index may list `linux/amd64/v3` ahead of plain `linux/amd64`. The
    /// first was taken, whose programs end on a CPU without those
    /// instructions.
    #[test]
    fn a_pull_takes_the_variant_that_every_cpu_runs() {
        for (arch, variants, taken) in [("amd64", ["v3", ""], ""), ("amd64", ["v2", "v1"], "v1"), ("arm64", ["v9", "v8"], "v8"), ("amd64", ["v3", "v2"], "v3")] {
            let mut routes = image_routes("linux", Some(arch), Some(arch));
            let (_, _, good) = routes[1].clone();
            let entry = |v: &str| {
                let digest = if v == taken { digest_of(&good) } else { digest_of(b"for newer CPUs") };
                json!({"mediaType": OCI_MANIFEST, "digest": digest, "size": good.len(), "platform": {"os": "linux", "architecture": arch, "variant": v}})
            };
            let index = json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": variants.map(entry)});
            routes[0].2 = serde_json::to_vec(&index).unwrap();
            pull_case(&format!("linux/{arch}"), routes, None);
        }
    }

    #[test]
    fn a_pull_keeps_the_index_as_its_root_with_only_its_platform_here() {
        let platform_manifest = |arch: &str| {
            let layer = format!("layer-{arch}").into_bytes();
            let cfg = serde_json::to_vec(&json!({"os": "linux", "architecture": arch, "config": {"Cmd": ["/bin/true"]}})).unwrap();
            let m = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": digest_of(&cfg), "size": cfg.len()},
                "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": digest_of(&layer), "size": layer.len()}]})).unwrap();
            (m, cfg, layer)
        };
        let (arm, arm_cfg, arm_layer) = platform_manifest("arm64");
        let (amd, _, _) = platform_manifest("amd64");
        let entry = |m: &[u8], arch: &str| json!({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": digest_of(m), "size": m.len(), "platform": {"os": "linux", "architecture": arch}});
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [entry(&amd, "amd64"), entry(&arm, "arm64")]})).unwrap();
        let (index_digest, arm_digest) = (digest_of(&index), digest_of(&arm));
        let routes = vec![
            ("/v2/test/repo/manifests/latest".to_owned(), "application/vnd.oci.image.index.v1+json", index.clone()),
            (format!("/v2/test/repo/manifests/{arm_digest}"), "application/vnd.oci.image.manifest.v1+json", arm.clone()),
            (format!("/v2/test/repo/blobs/{}", digest_of(&arm_cfg)), "application/vnd.oci.image.config.v1+json", arm_cfg),
            (format!("/v2/test/repo/blobs/{}", digest_of(&arm_layer)), "application/vnd.oci.image.layer.v1.tar+gzip", arm_layer),
        ];
        let dir = tmp_root("pull-root");
        let store = Store::open(&dir).unwrap();
        let (host, server) = registry_stub(routes);
        let reference = Reference::parse(&format!("{host}/test/repo:latest")).unwrap();
        let image = test_client().pull(&store, &reference, &Platform::parse("linux/arm64").unwrap(), &|_| {}).unwrap();
        quit(&host);
        let _ = server.join();

        assert_eq!((image.digest.as_str(), image.index_digest.as_deref(), image.root.as_deref()), (arm_digest.as_str(), Some(index_digest.as_str()), Some(index_digest.as_str())));
        assert_eq!(std::fs::read(store.blob_path(&index_digest).unwrap()).unwrap(), index, "the index as the registry served it");
        assert_eq!(std::fs::read(store.blob_path(&arm_digest).unwrap()).unwrap(), arm);
        let amd64 = Platform::parse("linux/amd64").unwrap();
        assert_eq!(store.platform_image(&image, &amd64).unwrap(), None, "a platform never pulled is not here");

        let (host, server) = push_stub();
        let target = Reference::parse(&format!("{host}/test/repo:v1")).unwrap();
        let one_platform = Mutex::new(Vec::new());
        let said = |p: PushProgress| {
            if let PushProgress::OnePlatform { index, manifest } = p {
                one_platform.lock().unwrap().push((index["digest"].clone(), index["size"].clone(), manifest["digest"].clone(), manifest["platform"]["architecture"].clone()));
            }
        };
        let (pushed, _) = test_client().push(&store, &image, &target, &said, &Cancel::new()).unwrap();
        quit(&host);
        let puts = server.join().unwrap();
        assert_eq!(pushed, arm_digest, "the pulled platform's own manifest");
        assert_eq!(puts.iter().map(|(r, t, b)| (r.as_str(), t.as_str(), b.as_slice())).collect::<Vec<_>>(), vec![("v1", "application/vnd.oci.image.manifest.v1+json", arm.as_slice())]);
        assert_eq!(one_platform.into_inner().unwrap(), vec![(json!(index_digest), json!(index.len()), json!(arm_digest), json!("arm64"))], "the push names the index and the manifest it sent instead, once");

        store.remove_image(&image.name).unwrap();
        assert_eq!(std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count(), 0, "removing the image frees its index and manifest too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pull_keeps_the_attestation_of_its_platform_alone() {
        let blob = |media: &str, bytes: &[u8]| json!({"mediaType": media, "digest": digest_of(bytes), "size": bytes.len()});
        let manifest = |cfg: &[u8], cfg_type: &str, layers: &[(&str, &[u8])]| {
            serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": blob(cfg_type, cfg), "layers": layers.iter().map(|(t, b)| blob(t, b)).collect::<Vec<_>>()})).unwrap()
        };
        let arm_cfg = serde_json::to_vec(&json!({"os": "linux", "architecture": "arm64"})).unwrap();
        let arm_layer = b"layer-arm64".to_vec();
        let arm = manifest(&arm_cfg, "application/vnd.oci.image.config.v1+json", &[("application/vnd.oci.image.layer.v1.tar+gzip", &arm_layer)]);
        let amd = manifest(b"{}", "application/vnd.oci.image.config.v1+json", &[]);
        let unknown = serde_json::to_vec(&json!({"architecture": "unknown", "os": "unknown"})).unwrap();
        let (provenance, sbom) = (b"{\"predicateType\":\"https://slsa.dev/provenance/v0.2\"}".to_vec(), b"{\"predicateType\":\"https://spdx.dev/Document\"}".to_vec());
        let attest = |statements: &[&[u8]]| manifest(&unknown, "application/vnd.oci.image.config.v1+json", &statements.iter().map(|b| ("application/vnd.in-toto+json", *b)).collect::<Vec<_>>());
        let (arm_att, amd_att) = (attest(&[&provenance, &sbom]), attest(&[b"other"]));
        let entry = |m: &[u8], arch: &str| json!({"mediaType": OCI_MANIFEST, "digest": digest_of(m), "size": m.len(), "platform": {"os": "linux", "architecture": arch}});
        let of = |m: &[u8], att: &[u8]| json!({"mediaType": OCI_MANIFEST, "digest": digest_of(att), "size": att.len(), "platform": {"os": "unknown", "architecture": "unknown"},
            "annotations": {"vnd.docker.reference.type": "attestation-manifest", "vnd.docker.reference.digest": digest_of(m)}});
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [entry(&amd, "amd64"), entry(&arm, "arm64"), of(&amd, &amd_att), of(&arm, &arm_att)]})).unwrap();
        let mut routes = vec![
            ("/v2/test/repo/manifests/latest".to_owned(), "application/vnd.oci.image.index.v1+json", index.clone()),
            (format!("/v2/test/repo/manifests/{}", digest_of(&arm)), OCI_MANIFEST, arm.clone()),
            (format!("/v2/test/repo/manifests/{}", digest_of(&arm_att)), OCI_MANIFEST, arm_att.clone()),
        ];
        for b in [&arm_cfg, &arm_layer, &unknown, &provenance, &sbom] {
            routes.push((format!("/v2/test/repo/blobs/{}", digest_of(b)), "application/octet-stream", b.clone()));
        }
        let dir = tmp_root("pull-attestation");
        let store = Store::open(&dir).unwrap();
        let (host, server) = registry_stub(routes);
        let reference = Reference::parse(&format!("{host}/test/repo:latest")).unwrap();
        let events = Mutex::new(Vec::new());
        let image = test_client().pull(&store, &reference, &Platform::parse("linux/arm64").unwrap(), &|p| events.lock().unwrap().push(p)).unwrap();
        quit(&host);
        let _ = server.join();

        let events = events.into_inner().unwrap();
        let statements: Vec<(String, bool)> = events
            .iter()
            .filter_map(|p| match p {
                Progress::Statement { digest, cached } => Some((digest.clone(), *cached)),
                _ => None,
            })
            .collect();
        assert_eq!(statements, vec![(digest_of(&provenance), false), (digest_of(&sbom), false)], "each statement, not the attestation's config, once it is down: {events:?}");
        let layers: Vec<(&str, &str)> = events
            .iter()
            .filter_map(|p| match p {
                Progress::Layer { digest, media_type, .. } => Some((digest.as_str(), media_type.as_str())),
                _ => None,
            })
            .collect();
        let arm_layer_digest = digest_of(&arm_layer);
        assert_eq!(layers, vec![(arm_layer_digest.as_str(), "application/vnd.oci.image.layer.v1.tar+gzip")], "each layer with its media type");
        let here = |b: &[u8]| store.blob_path(&digest_of(b)).unwrap().is_file();
        assert_eq!(std::fs::read(store.blob_path(&digest_of(&arm_att)).unwrap()).unwrap(), arm_att, "the attestation as the registry served it");
        assert!([&unknown, &provenance, &sbom].iter().all(|b| here(b)), "its config and statements");
        assert!(!here(&amd_att), "another platform's attestation is not fetched");
        let kept = store.blobs_of(&image);
        assert!([&arm_att, &unknown, &provenance, &sbom].iter().all(|b| kept.contains(&digest_of(b))), "the root keeps them");
        store.remove_image(&image.name).unwrap();
        assert_eq!(std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count(), 0, "removing the image frees them too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// moby's pull asks for the referrers of the attestation it fetches,
    /// through the referrers API or else the `sha256-HEX` tag, and keeps the
    /// signatures and sigstore bundles with it; other artifacts stay behind.
    #[test]
    fn a_pull_keeps_the_signatures_the_registry_lists_for_its_attestation() {
        let blob = |media: &str, bytes: &[u8]| json!({"mediaType": media, "digest": digest_of(bytes), "size": bytes.len()});
        let cfg = serde_json::to_vec(&json!({"os": "linux", "architecture": "arm64"})).unwrap();
        let layer = b"layer".to_vec();
        let image = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": blob("application/vnd.oci.image.config.v1+json", &cfg), "layers": [blob("application/vnd.oci.image.layer.v1.tar+gzip", &layer)]})).unwrap();
        let (unknown, statement) = (b"{\"architecture\":\"unknown\",\"os\":\"unknown\"}".to_vec(), b"{\"predicateType\":\"https://slsa.dev/provenance/v0.2\"}".to_vec());
        let att = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": blob("application/vnd.oci.image.config.v1+json", &unknown), "layers": [blob("application/vnd.in-toto+json", &statement)]})).unwrap();
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": [
            {"mediaType": OCI_MANIFEST, "digest": digest_of(&image), "size": image.len(), "platform": {"os": "linux", "architecture": "arm64"}},
            {"mediaType": OCI_MANIFEST, "digest": digest_of(&att), "size": att.len(), "platform": {"os": "unknown", "architecture": "unknown"},
             "annotations": {"vnd.docker.reference.type": "attestation-manifest", "vnd.docker.reference.digest": digest_of(&image)}}]})).unwrap();
        let referrer = |artifact: &str, content: &[u8]| {
            serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "artifactType": artifact, "config": blob("application/vnd.oci.empty.v1+json", b"{}"), "layers": [blob(artifact, content)], "subject": blob(OCI_MANIFEST, &att)})).unwrap()
        };
        let (bundle, other_content) = (b"{\"bundle\":true}".to_vec(), b"{\"other\":true}".to_vec());
        let (signed, other) = (referrer(SIGNATURES[1], &bundle), referrer("application/vnd.example.other+json", &other_content));
        let listed = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": [
            {"mediaType": OCI_MANIFEST, "digest": digest_of(&signed), "size": signed.len(), "artifactType": SIGNATURES[1]},
            {"mediaType": OCI_MANIFEST, "digest": digest_of(&other), "size": other.len(), "artifactType": "application/vnd.example.other+json"}]})).unwrap();
        for listed_at in [format!("/v2/test/repo/referrers/{}", digest_of(&att)), format!("/v2/test/repo/manifests/{}", digest_of(&att).replacen(':', "-", 1))] {
            let mut routes = vec![
                ("/v2/test/repo/manifests/latest".to_owned(), OCI_INDEX, index.clone()),
                (format!("/v2/test/repo/manifests/{}", digest_of(&image)), OCI_MANIFEST, image.clone()),
                (format!("/v2/test/repo/manifests/{}", digest_of(&att)), OCI_MANIFEST, att.clone()),
                (format!("/v2/test/repo/manifests/{}", digest_of(&signed)), OCI_MANIFEST, signed.clone()),
                (format!("/v2/test/repo/manifests/{}", digest_of(&other)), OCI_MANIFEST, other.clone()),
                (listed_at.clone(), OCI_INDEX, listed.clone()),
            ];
            for b in [&cfg, &layer, &unknown, &statement, &b"{}".to_vec(), &bundle, &other_content] {
                routes.push((format!("/v2/test/repo/blobs/{}", digest_of(b)), "application/octet-stream", b.clone()));
            }
            let dir = tmp_root("pull-referrers");
            let store = Store::open(&dir).unwrap();
            let (host, server) = registry_stub(routes);
            let reference = Reference::parse(&format!("{host}/test/repo:latest")).unwrap();
            let pulled = test_client().pull(&store, &reference, &Platform::parse("linux/arm64").unwrap(), &|_| {}).unwrap();
            quit(&host);
            let _ = server.join();

            assert_eq!(store.root_referrers(&digest_of(&index)).unwrap(), vec![(digest_of(&att), digest_of(&signed))], "listed at {listed_at}");
            let kept = store.blobs_of(&pulled);
            assert!([&signed, &bundle, &b"{}".to_vec()].iter().all(|b| kept.contains(&digest_of(b))), "the bundle and its blobs stay with the image");
            assert!(!store.blob_path(&digest_of(&other)).unwrap().is_file(), "another artifact is not fetched");
            store.remove_image(&pulled.name).unwrap();
            assert_eq!(std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count(), 0, "removing the image frees its referrers too");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A manifest PUT as the registry got it: (reference, content type, body).
    type ManifestPut = (String, String, Vec<u8>);

    type Logins = std::sync::Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// A registry on loopback that takes pushes: blob HEADs answer 404,
    /// uploads are accepted, and every manifest PUT is kept.
    fn push_stub() -> (String, std::thread::JoinHandle<Vec<ManifestPut>>) {
        push_stub_with(String::new(), None)
    }

    /// [`push_stub`] whose uploads go to `uploads` (a URL's start, or empty
    /// for a path), and which asks for a login if there are `logins`: each
    /// request with its method and what it logged in with goes there.
    fn push_stub_with(uploads: String, logins: Option<Logins>) -> (String, std::thread::JoinHandle<Vec<ManifestPut>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let mut puts = Vec::new();
            listener.set_nonblocking(true).unwrap();
            let end = Instant::now() + Duration::from_secs(20);
            while Instant::now() < end {
                let Ok((mut c, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                c.set_nonblocking(false).unwrap();
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && c.read(&mut b).unwrap_or(0) == 1 {
                    head.push(b[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                if head.starts_with("QUIT") || head.is_empty() {
                    break;
                }
                let mut words = head.lines().next().unwrap_or_default().split_whitespace();
                let (method, path) = (words.next().unwrap_or_default().to_owned(), words.next().unwrap_or_default().to_owned());
                let header = |name: &str| head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_owned()));
                let mut body = vec![0u8; header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0)];
                if c.read_exact(&mut body).is_err() {
                    // A push that was cancelled.
                    continue;
                }
                let login = header("authorization");
                let asks = logins.is_some() && login.is_none();
                if let Some(seen) = &logins {
                    seen.lock().unwrap().push((method.clone(), login));
                }
                let accepted = format!("202 Accepted\r\nLocation: {uploads}/v2/test/repo/blobs/uploads/u1");
                let status = match method.as_str() {
                    // The first request, which every push begins with.
                    "HEAD" if asks => "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"r\"",
                    "HEAD" => "404 Not Found",
                    "POST" => &accepted,
                    _ => {
                        if let Some((_, reference)) = path.split_once("/manifests/") {
                            puts.push((reference.to_owned(), header("content-type").unwrap_or_default(), body));
                        }
                        "201 Created"
                    }
                };
                let _ = c.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes());
            }
            puts
        });
        (host, server)
    }

    /// The registry says where to upload, and may name any host, which then
    /// got the user's password.
    #[test]
    fn a_push_gives_the_login_to_its_registry_alone() {
        let root_dir = tmp_root("push-elsewhere");
        let store = Store::open(&root_dir).unwrap();
        let lease = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = lease.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (layer, size) = put(b"layer");
        let config = json!({"os": "linux", "architecture": "amd64", "config": {}, "rootfs": {"type": "layers", "diff_ids": [layer]}});
        let (digest, _) = put(config.to_string().as_bytes());
        let layer = crate::Layer { digest: layer, size, media_type: "application/vnd.oci.image.layer.v1.tar".into() };
        let image = crate::archive::from_config("app:latest".into(), &digest, &config, vec![layer]).unwrap();
        let (elsewhere, here) = (Logins::default(), Logins::default());
        let (other, there) = push_stub_with(String::new(), Some(elsewhere.clone()));
        let (host, server) = push_stub_with(format!("http://{other}"), Some(here.clone()));
        let login = Credentials { username: "me".into(), password: "secret".into(), ..Credentials::default() };
        let target = Reference::parse(&format!("{host}/test/repo:v1")).unwrap();
        let pushed = test_client().with_credentials(Some(login)).push(&store, &image, &target, &|_| {}, &Cancel::new());
        quit(&host);
        quit(&other);
        assert_eq!((pushed.is_ok(), server.join().unwrap().len(), there.join().unwrap().len()), (true, 1, 0));
        assert_eq!(*elsewhere.lock().unwrap(), vec![("PUT".to_owned(), None); 2], "the config and the layer, without the login");
        assert!(here.lock().unwrap().iter().skip(1).all(|(_, login)| login.is_some()));
        std::fs::remove_dir_all(&root_dir).unwrap();
    }

    /// A registry that redirects to another host, a layer to its store say,
    /// left the user's password to a token server of that one's choice.
    #[test]
    fn a_host_a_registry_redirects_to_gets_no_login() {
        // Until a request that `answer` answers with None: what it was sent.
        let serve = |answer: Box<dyn Fn(&str, &str) -> Option<String> + Send>| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let host = listener.local_addr().unwrap().to_string();
            let own = host.clone();
            let seen = std::thread::spawn(move || {
                let mut heads = Vec::new();
                for c in listener.incoming() {
                    let mut c = c.unwrap();
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") && c.read(&mut b).unwrap_or(0) == 1 {
                        head.push(b[0]);
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let Some(said) = answer(&head, &own) else { break };
                    let _ = c.write_all(format!("HTTP/1.1 {said}\r\nConnection: close\r\n\r\n").as_bytes());
                    heads.push(head);
                }
                heads
            });
            (host, seen)
        };
        let (other, asked) = serve(Box::new(|head, own| match head.split(' ').nth(1)? {
            path if path.starts_with("/token") => Some("200 OK\r\nContent-Length: 13".to_owned()),
            _ if head.starts_with("QUIT") => None,
            _ => Some(format!("401 Unauthorized\r\nContent-Length: 0\r\nWWW-Authenticate: Bearer realm=\"http://{own}/token\"")),
        }));
        let to = other.clone();
        let (host, _) = serve(Box::new(move |head, _| (!head.starts_with("QUIT")).then(|| format!("307 Temporary Redirect\r\nContent-Length: 0\r\nLocation: http://{to}/x"))));
        let login = Credentials { username: "me".into(), password: "secret".into(), ..Credentials::default() };
        let client = test_client().with_credentials(Some(login));
        let (tags, login) = (client.all_tags(&Reference::parse(&format!("{host}/test/repo:v1")).unwrap()), client.login(&host));
        quit(&host);
        quit(&other);
        let asked = asked.join().unwrap();
        assert!(asked.len() == 2 && asked.iter().all(|head| head.starts_with("GET /x ") && !head.to_ascii_lowercase().contains("authorization")), "{asked:?}");
        assert!(tags.is_err(), "{tags:?}");
        assert!(matches!(login, Err(Error::LoginRefused { status: 401, .. })), "{login:?}");
    }

    #[test]
    fn an_origin_is_a_scheme_a_host_and_a_port() {
        let base = "https://reg.example";
        for (url, same) in [
            ("https://reg.example/v2/x?a=b", true),
            ("HTTPS://Reg.Example:443/v2/", true),
            ("http://reg.example/v2/", false),
            ("https://reg.example:80/v2/", false),
            ("https://reg.example.evil/v2/", false),
            ("https://reg.example@evil/v2/", false),
            ("https://evil/reg.example/", false),
            ("https://evil?https://reg.example/", false),
            ("reg.example/v2/", false),
            ("", false),
        ] {
            assert_eq!(same_origin(url, base), same, "{url}");
        }
        assert!(same_origin("http://[::1]:80/", "http://[::1]") && !same_origin("http://[::1]:5000/", "http://[::1]"));
    }

    /// After Ctrl-C a push went on to the end and gave the tag to the image.
    #[test]
    fn a_cancelled_push_stops_in_a_blob_and_leaves_the_tag() {
        let root_dir = tmp_root("push-cancel");
        let store = Store::open(&root_dir).unwrap();
        let lease = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = lease.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (layer, size) = put(&vec![7; 1 << 20]);
        let config = json!({"os": "linux", "architecture": "amd64", "config": {}, "rootfs": {"type": "layers", "diff_ids": [layer]}});
        let (digest, _) = put(config.to_string().as_bytes());
        let layer = crate::Layer { digest: layer, size, media_type: "application/vnd.oci.image.layer.v1.tar".into() };
        let image = crate::archive::from_config("app:latest".into(), &digest, &config, vec![layer]).unwrap();
        let (host, server) = push_stub();
        let target = Reference::parse(&format!("{host}/test/repo:v1")).unwrap();
        let cancel = Cancel::new();
        let said = |p: PushProgress| match p {
            PushProgress::Uploading { .. } => cancel.cancel(),
            PushProgress::Pushed { .. } => panic!("the layer was sent"),
            _ => {}
        };
        let result = test_client().push(&store, &image, &target, &said, &cancel);
        quit(&host);
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert!(server.join().unwrap().is_empty(), "no manifest");
        std::fs::remove_dir_all(&root_dir).unwrap();
    }

    #[test]
    fn a_push_replays_the_root_with_every_manifest_it_lists() {
        let root_dir = tmp_root("push-root");
        let store = Store::open(&root_dir).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let manifest_for = |arch: &str| {
            let (config, config_size) = put(&serde_json::to_vec(&json!({"os": "linux", "architecture": arch, "config": {}})).unwrap());
            let (layer, layer_size) = put(format!("layer-{arch}").as_bytes());
            let m = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.docker.distribution.manifest.v2+json",
                "config": {"mediaType": "application/vnd.docker.container.image.v1+json", "digest": config, "size": config_size},
                "layers": [{"mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip", "digest": layer, "size": layer_size}]})).unwrap();
            let (digest, size) = put(&m);
            json!({"mediaType": "application/vnd.docker.distribution.manifest.v2+json", "digest": digest, "size": size, "platform": {"os": "linux", "architecture": arch}})
        };
        let (arm, amd) = (manifest_for("arm64"), manifest_for("amd64"));
        let list = "application/vnd.docker.distribution.manifest.list.v2+json";
        let index_bytes = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": list, "manifests": [arm.clone(), amd.clone()]})).unwrap();
        let (root, _) = put(&index_bytes);
        let image = store.root_image("app:latest".into(), &root).unwrap();

        let (host, server) = push_stub();
        let target = Reference::parse(&format!("{host}/test/repo:v1")).unwrap();
        let (digest, size) = test_client().push(&store, &image, &target, &|_| {}, &Cancel::new()).unwrap();
        quit(&host);
        let puts = server.join().unwrap();
        assert_eq!((digest.as_str(), size), (root.as_str(), index_bytes.len() as u64), "the registry's digest is the image's own");
        let refs: Vec<&str> = puts.iter().map(|(r, _, _)| r.as_str()).collect();
        assert_eq!(refs, vec![arm["digest"].as_str().unwrap(), amd["digest"].as_str().unwrap(), "v1"], "children by digest, then the root under the tag");
        assert_eq!((puts[2].1.as_str(), puts[2].2.as_slice()), (list, index_bytes.as_slice()));
        assert_eq!(puts[0].1, "application/vnd.docker.distribution.manifest.v2+json");

        let other = if image.digest == arm["digest"] { &amd } else { &arm };
        let other_manifest = store.read_manifest(other["digest"].as_str().unwrap()).unwrap();
        std::fs::remove_file(store.blob_path(other_manifest["layers"][0]["digest"].as_str().unwrap()).unwrap()).unwrap();
        let own = image.digest.clone();
        let image = image.tagged("elsewhere/app:latest".into());
        let (host, server) = push_stub();
        let target = Reference::parse(&format!("{host}/test/repo:v1")).unwrap();
        let one_platform = std::sync::atomic::AtomicBool::new(false);
        let said = |p: PushProgress| {
            if matches!(p, PushProgress::OnePlatform { .. }) {
                one_platform.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        };
        let (digest, _) = test_client().push(&store, &image, &target, &said, &Cancel::new()).unwrap();
        quit(&host);
        let puts = server.join().unwrap();
        assert_eq!(digest, own);
        assert_eq!(puts.iter().map(|(r, _, _)| r.as_str()).collect::<Vec<_>>(), vec!["v1"]);
        assert_eq!(puts[0].2, std::fs::read(store.blob_path(&own).unwrap()).unwrap());
        assert!(one_platform.load(std::sync::atomic::Ordering::Relaxed), "the push says it sent one platform");
        let _ = std::fs::remove_dir_all(&root_dir);
    }

    /// An authority of this test's, and `localhost`'s certificate from it.
    const AUTHORITY: &str = "-----BEGIN CERTIFICATE-----
MIIBhTCCASugAwIBAgIUBKmnViTMt5mZZgHyUuJzOP+ebGgwCgYIKoZIzj0EAwIw
FzEVMBMGA1UEAwwMY3RycyB0ZXN0IENBMCAXDTI2MTIyNzA3NDYxMFoYDzIxMjYx
MjAzMDc0NjEwWjAXMRUwEwYDVQQDDAxjdHJzIHRlc3QgQ0EwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAAQkiGBGhFfCq0yKlCmOSnDrVYjkVnqxxPT/vyKezBre6mKt
46lCtZOhF/qoJ306Wqi1yy5gsTWTftO87nla/98Eo1MwUTAdBgNVHQ4EFgQUVxD6
QaP7GYQg7tB7nkqKnhGzK6AwHwYDVR0jBBgwFoAUVxD6QaP7GYQg7tB7nkqKnhGz
K6AwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBFAiBsCM9+0P6GS2eu
iCbT66vDk21XKM5c9zp2HoVyP7To5QIhAIjH39bOpnT1iWQ2VOK/hRRtTQz3GSN+
2wT40ubevyMz
-----END CERTIFICATE-----
";
    const LEAF: &str = "-----BEGIN CERTIFICATE-----
MIIBszCCAVmgAwIBAgIULpjR6Y1/eHG1dd6lNfdM1PGQQKcwCgYIKoZIzj0EAwIw
FzEVMBMGA1UEAwwMY3RycyB0ZXN0IENBMCAXDTI2MTIyNzA3NDYxMFoYDzIxMjYx
MjAzMDc0NjEwWjAUMRIwEAYDVQQDDAljdHJzIHRlc3QwWTATBgcqhkjOPQIBBggq
hkjOPQMBBwNCAATZnppwPmLSie3+f57HKC9t5HfPIj4uXB5cU6BwNBbD3AxgnODN
xib81fZQG6BNykZsXgs5RVKTy3cJs+zLogFxo4GDMIGAMBQGA1UdEQQNMAuCCWxv
Y2FsaG9zdDAJBgNVHRMEAjAAMB0GA1UdJQQWMBQGCCsGAQUFBwMBBggrBgEFBQcD
AjAdBgNVHQ4EFgQUWAOxLzOL2Or+rI2ErTa1yKpnW0IwHwYDVR0jBBgwFoAUVxD6
QaP7GYQg7tB7nkqKnhGzK6AwCgYIKoZIzj0EAwIDSAAwRQIhAPv/LstrkypIPeun
poqCi2WSdYk5SXpwvNt/mAAsZHONAiBgalp5ajSftcbjXU6wZFe1O294pTPE9Qy2
/ie3ULW3yw==
-----END CERTIFICATE-----
";
    const LEAF_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgNTRKrq2wsnJaRLft
aJb85qFG0ZPgFThhM4qHC1oz3eWhRANCAATZnppwPmLSie3+f57HKC9t5HfPIj4u
XB5cU6BwNBbD3AxgnODNxib81fZQG6BNykZsXgs5RVKTy3cJs+zLogFx
-----END PRIVATE KEY-----
";

    /// `localhost`'s certificate that nobody else signed, one that ended in
    /// 2021, and their keys, as `openssl req -x509` makes them.
    const SELF_SIGNED: &str = "-----BEGIN CERTIFICATE-----
MIIBojCCAUmgAwIBAgIUOxACnV71bZBHGLmaQV+rNPe2FoEwCgYIKoZIzj0EAwIw
GzEZMBcGA1UEAwwQY3RycyB0ZXN0IHNlcnZlcjAgFw0yNjEyMjcwODA4MTBaGA8y
MTI2MTIwMzA4MDgxMFowGzEZMBcGA1UEAwwQY3RycyB0ZXN0IHNlcnZlcjBZMBMG
ByqGSM49AgEGCCqGSM49AwEHA0IABETYRQVHLvoiJxJ8pJ4woMugDnyahZhY29jc
8qjymyix6Beu0TlnDzhBoEFkdMJkDWJH0qoZRnLLSK0HSddgqdijaTBnMB0GA1Ud
DgQWBBQUP1WemnXSXQhMmm8THeBUZrQUgDAfBgNVHSMEGDAWgBQUP1WemnXSXQhM
mm8THeBUZrQUgDAPBgNVHRMBAf8EBTADAQH/MBQGA1UdEQQNMAuCCWxvY2FsaG9z
dDAKBggqhkjOPQQDAgNHADBEAiB0m1bQjR/sdVhTRzZZDNtVvOvyNk2BD49SsVIw
3ZczyAIgFXHocG0QGWZNqPuUVHsY9FgdwRDePo1d2IxVdR7uzFk=
-----END CERTIFICATE-----
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgYwy3IEr377r/lP+w
mIPQewzLS9gsrbU+i3Nh67RjHTShRANCAARE2EUFRy76IicSfKSeMKDLoA58moWY
WNvY3PKo8psosegXrtE5Zw84QaBBZHTCZA1iR9KqGUZyy0itB0nXYKnY
-----END PRIVATE KEY-----
";
    const ENDED: &str = "-----BEGIN CERTIFICATE-----
MIIBZjCCAQ2gAwIBAgIBATAKBggqhkjOPQQDAjAYMRYwFAYDVQQDDA1jdHJzIHRl
c3Qgb2xkMB4XDTIwMDEwMTAwMDAwMFoXDTIxMDEwMTAwMDAwMFowGDEWMBQGA1UE
AwwNY3RycyB0ZXN0IG9sZDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABGcK6NWp
FYAwp/PM8NKFMScBzyJorJtsYaO8Ra4Fr78JF5PvBCgeUByojggCrxeCTAyLUjDX
gT19PDnQvB7/0MGjSDBGMA8GA1UdEwEB/wQFMAMBAf8wFAYDVR0RBA0wC4IJbG9j
YWxob3N0MB0GA1UdDgQWBBQ8yfKM5TLjF3nBinv8C1gGu6bEejAKBggqhkjOPQQD
AgNHADBEAiBibxcH4+RUG170rorR10T4AKl0tGSfB0S3w7IPK40RzQIgHvNyhPhG
3yM/MHfXhi0X/MoQZ44/O86fMXIs4MEOQ8k=
-----END CERTIFICATE-----
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgxZfRqabkXN7lwFB3
LNgrjsXjnyh5hNm7aLwMSaZ9cpahRANCAARnCujVqRWAMKfzzPDShTEnAc8iaKyb
bGGjvEWuBa+/CReT7wQoHlAcqI4IAq8XgkwMi1Iw14E9fTw50Lwe/9DB
-----END PRIVATE KEY-----
";

    /// The certificates that this machine has for the registries of the tests.
    fn certificates(host: &str) -> Result<Option<TlsSettings>, String> {
        match host {
            "own.example:5000" => Ok(Some(trusting(AUTHORITY))),
            "known.example:5000" => {
                let mut settings = TlsSettings::default();
                settings.add_identity(crate::http_client::ClientIdentity::from_pem(LEAF.as_bytes(), LEAF_KEY.as_bytes()).unwrap());
                Ok(Some(settings))
            }
            "broken.example" | "broken.example:5000" => Err("missing key client.key".into()),
            _ => Ok(None),
        }
    }

    fn serve_tls(pem: &str) -> String {
        serve_tls_to(pem, None)
    }

    fn serve_tls_to(pem: &str, clients: Option<&str>) -> String {
        serve_tls_with(pem, clients, rustls::DEFAULT_VERSIONS)
    }

    /// Answers every request on this machine's `localhost` with `hi`, as the
    /// server that `pem` holds the certificate and the key of. With `clients`
    /// only to one that shows a certificate from that authority.
    fn serve_tls_with(pem: &str, clients: Option<&str>, versions: &[&'static rustls::SupportedProtocolVersion]) -> String {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let chain = vec![CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()];
        let provider = TlsSettings::default().client_config().unwrap().crypto_provider().clone();
        let key = provider.key_provider.load_private_key(PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap()).unwrap();
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone()).with_protocol_versions(versions).unwrap();
        let builder = match clients {
            None => builder.with_no_client_auth(),
            Some(authority) => {
                let mut roots = rustls::RootCertStore::empty();
                roots.add(CertificateDer::from_pem_slice(authority.as_bytes()).unwrap()).unwrap();
                builder.with_client_cert_verifier(rustls::server::WebPkiClientVerifier::builder_with_provider(roots.into(), provider).build().unwrap())
            }
        };
        let server = std::sync::Arc::new(builder.with_cert_resolver(std::sync::Arc::new(rustls::sign::SingleCertAndKey::from(rustls::sign::CertifiedKey::new(chain, key)))));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://localhost:{}/token", listener.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let mut tls = rustls::StreamOwned::new(rustls::ServerConnection::new(server.clone()).unwrap(), tcp);
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && tls.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi");
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }
        });
        url
    }

    fn trusting(roots: &str) -> TlsSettings {
        let mut settings = TlsSettings::default();
        assert!(settings.append_roots_pem(roots.as_bytes()));
        settings
    }

    /// What Docker's documentation has a person make for a registry of their
    /// own: one certificate, which the registry shows and `ca.crt` holds.
    #[test]
    fn a_servers_own_certificate_is_trusted_where_it_is_given() {
        let ask = |url: String, roots: &str| Transport::with_tls(&trusting(roots)).unwrap().send(Request::get(url)).map(|r| r.text(10).unwrap()).map_err(|e| e.to_string());
        assert_eq!(ask(serve_tls(SELF_SIGNED), SELF_SIGNED).unwrap(), "hi");
        let other = ask(serve_tls(SELF_SIGNED), ENDED).unwrap_err();
        assert!(other.ends_with("x509: certificate signed by unknown authority"), "{other}");
        let ended = ask(serve_tls(ENDED), ENDED).unwrap_err();
        assert!(ended.contains("x509: ") && ended.contains("expired at 1609459200"), "{ended}");
        let by_address = ask(serve_tls(SELF_SIGNED).replace("localhost", "127.0.0.1"), SELF_SIGNED).unwrap_err();
        assert!(by_address.ends_with("certificate is valid for localhost, not 127.0.0.1"), "{by_address}");
    }

    /// A registry with a company's own certificate, and what it names for
    /// its tokens or blobs, is trusted by the certificates kept for that
    /// registry, and by no other's.
    #[test]
    fn a_registrys_own_certificates_hold_for_what_it_is_asked() {
        let url = serve_tls(&format!("{LEAF}{LEAF_KEY}"));
        set_certificate_source(certificates);
        let client = Client::new();
        let get = |registry: &str| client.send(registry, Request::get(url.clone()));
        for registry in ["own.example:5000", "https://own.example:5000/prefix/"] {
            assert_eq!(get(registry).unwrap().text(10).unwrap(), "hi", "{registry}");
        }
        for registry in ["own.example", "docker.io"] {
            let Err(e) = get(registry) else { panic!("{registry} trusts it") };
            // A Mac's own check says first that the certificate holds for too long.
            let words = if cfg!(target_os = "macos") { "certificate is not standards compliant" } else { "tls: failed to verify certificate: x509: certificate signed by unknown authority" };
            assert!(e.to_string().contains(words), "{e}");
        }
        let Err(e) = get("broken.example") else { panic!("its certificates were left out") };
        assert_eq!(e.to_string(), "missing key client.key");
    }

    /// A certificate of X.509 version 1, as `openssl x509 -req` makes it, and
    /// its key. Go reads one, as a client's and as a server's that is not
    /// checked; both were refused.
    #[test]
    fn a_certificate_of_the_first_version_is_read() {
        const FIRST: &str = "-----BEGIN CERTIFICATE-----
MIIBHzCBxgIUH5nmcJdKLlNGkjOL5g3YNSzZZWUwCgYIKoZIzj0EAwIwDTELMAkG
A1UEAwwCY2EwIBcNMjYxMjI3MDgyNDUxWhgPMjEyNjEyMDMwODI0NTFaMBYxFDAS
BgNVBAMMC25hcy5leGFtcGxlMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAESq1V
2Sd6w8UAYKEHHj9qKRb6wZ+YLmXrxu6T1Wbwz72AgU9RLgc4B6pb5iUP9hx14f4y
rmHys+gxLKgE7jmw4DAKBggqhkjOPQQDAgNIADBFAiEAit5kUN/v0ySD4U4bAacY
qHpGtrJBLISQNXMCQqxuN4UCIEkwKa1Tz5dRnknlyILfK2uC2eoP+tc4w1U2X79l
yi+a
-----END CERTIFICATE-----
";
        const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgFFxA/DBLQ55EwgH2
sxJvnwrqunoT4tdEXkIiaua8u6qhRANCAARKrVXZJ3rDxQBgoQceP2opFvrBn5gu
ZevG7pPVZvDPvYCBT1EuBzgHqlvmJQ/2HHXh/jKuYfKz6DEsqATuObDg
-----END PRIVATE KEY-----
";
        const RSA: &str = "-----BEGIN CERTIFICATE-----
MIIB6zCCAZECFB+Z5nCXSi5TRpIzi+YN2DUs2WVmMAoGCCqGSM49BAMCMA0xCzAJ
BgNVBAMMAmNhMCAXDTI2MTIyNzA4NTczN1oYDzIxMjYxMjAzMDg1NzM3WjAWMRQw
EgYDVQQDDAtuYXMuZXhhbXBsZTCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoC
ggEBAN372uhBdFalVSp325G2r9e0V8PNlNK6MrD9b0crasNEkjvGGOozUYlbelcw
msTx6syEcdAKSY+UY5ElRIIBLE1jzUsS+M2SEbLuD5vFBJcPF++WhQ2MtKnTFxnx
seXv1Y9GGFJPItPKGcfDwU6QwsgfcPeC8scHYQukToEIOekglhv1w1PLKeGzMyE5
3A7BoauTHRdcwc13Crwl6flHBEe/D0X3L9QXI9Ile8hPbdF5MOQb3gTAKjqCUGrJ
yg4hcGgvwrQO/zHYZDVSMpI6/hzxDQevMQBaurGkOMPfte8j4rOfClpR88/ctW8j
JSHtHLzUV4xsNKKAgWDmtttqUP8CAwEAATAKBggqhkjOPQQDAgNIADBFAiAb5+ZJ
tAYZoO9avyq4/nVHDImQubUhdkwwO264dKkIVAIhAMgULfu3j1cSlZVgReBVsHzw
LvCmp3p6CUB1OfEwU+vC
-----END CERTIFICATE-----
-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDd+9roQXRWpVUq
d9uRtq/XtFfDzZTSujKw/W9HK2rDRJI7xhjqM1GJW3pXMJrE8erMhHHQCkmPlGOR
JUSCASxNY81LEvjNkhGy7g+bxQSXDxfvloUNjLSp0xcZ8bHl79WPRhhSTyLTyhnH
w8FOkMLIH3D3gvLHB2ELpE6BCDnpIJYb9cNTyynhszMhOdwOwaGrkx0XXMHNdwq8
Jen5RwRHvw9F9y/UFyPSJXvIT23ReTDkG94EwCo6glBqycoOIXBoL8K0Dv8x2GQ1
UjKSOv4c8Q0HrzEAWrqxpDjD37XvI+KznwpaUfPP3LVvIyUh7Ry81FeMbDSigIFg
5rbbalD/AgMBAAECggEADjQ65iimCpNKt0xzEshXSRyjjwZdEvzSGIwm7i1jh/of
x05eMsI04e6mDeUwyhBWv15sL+0wlszecB+r2gu8K3mK3dZpcDH8CvB7tDJvoEDZ
fb2qZtsNhl5Y+JKEGRv3FNNd5ApnRpkEfElU2bOemxKT9mp9IWoh9g497bi6h+Ws
4VP7rzvdmqUs0OkPsdlRMgKyZU7DRN8BuhbCpNG8fIvDcvG1W2a71YaNiQBtsVpU
y0ienvgjTosB3LTPJYILiKcQZPQ2JvEEHW1aFvJqVyR3hcP5YN5GdAxfbasVCcPz
27uqcJpjdaCZZuqeJ4ZDkvvlDLl7R1b7hef8SZxjNQKBgQDz0Rv08+ntBG6DMNfu
iAYPNP6YGhomVyBKyL5+GLy3WyT/YBexl27wxTG1iT05SoIXIJZ/hvctucHqsPHn
t/Eh6TBMK/J0/VdC2FtrvUhVYnjX1EbXbkqYRSa8Ygq8rGuk9YBEQojvJyuXPevb
KxY7rxIkmF9yltSlMYUSRRGdLQKBgQDpE3WJMfgzhgPrPaUSrcV9UiwaxHoYHJ0Z
rxAUZGDUvHtLd40+npIWCZoAVEGwEaG3tyoMf/9cu3We6fARUsn1ghr2NciIbObF
GCK6ue8xQZP5XFb5KBtY8wxOcR+fErzIGBI/prynAxlDGBgPIwrS79EnST0jLprO
TcBv1kB6WwKBgQDOvn5KU5oElUFwlTZE2arpsjJAn8GUyURkpZyCKE+92teghMcS
nCpCl7PzD5COyBNPsR5svPFUILPCYpB9wIgEDUwbCxjpAvm/gN7kmPiBDqMRwLrh
anBudhTGoQwhuML+ef5t401iHYDlGmioy/xqV6W2yk4FSMi/2yHPwCmTcQKBgHit
76SKr/WVhT/vGiJywRejTVzKsGD9p8Ydo5i7ZHuh38DydLqghglNDWTwO1a7ul0S
RH5WY9US5tLSU8/UaudoZydmL5+bq10PoyPFk/iP+NsbGZlGT+qdZZjT78iAfiio
dgJpBbL/4rufpQ1pWnhfXY8W18X4ooUBMwt1BsuTAoGBAOVJBAjJP4MY2TnFa5T8
uMDYxYpNMGRyOmYQtS0SgOnIDf/SJT2BCz8lqbqt6QyHTwdAeGeKWCNhacrlBlrX
GADO8LtnMISFAmv07pZZgwacJk1NbiUZTuTVU5BW/mwtMpoKSbt+8VcXA+rK3MAt
c7ZAK3H2AGMdaRaJ/a/bHmsS
-----END PRIVATE KEY-----
";
        use crate::http_client::{ClientIdentity, KeyPairError};
        assert!(ClientIdentity::from_pem(FIRST.as_bytes(), KEY.as_bytes()).is_ok());
        assert!(matches!(ClientIdentity::from_pem(FIRST.as_bytes(), LEAF_KEY.as_bytes()), Err(KeyPairError::KeyMismatch)));
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let ask = |pem: String| Transport::with_tls(&TlsSettings::default().unchecked()).unwrap().send(Request::get(serve_tls_with(&pem, None, &[version])));
            assert_eq!(ask(format!("{FIRST}{KEY}")).unwrap().text(10).unwrap(), "hi");
            assert_eq!(ask(RSA.to_owned()).unwrap().text(10).unwrap(), "hi");
            assert!(ask(format!("{FIRST}{LEAF_KEY}")).is_err(), "it has not the certificate's key");
        }
    }

    /// A registry that was set as insecure and asks for a client certificate,
    /// all names being known to a proxy alone. It was asked without one, and
    /// then over plain HTTP.
    #[test]
    fn an_insecure_registry_gets_the_client_certificate() {
        static PROXY: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
        static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let url = serve_tls_to(SELF_SIGNED, Some(AUTHORITY));
        let server: std::net::SocketAddr = url.replace("https://localhost", "127.0.0.1").trim_end_matches("/token").parse().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        PROXY.set(listener.local_addr().unwrap().port()).unwrap();
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_owned();
                SEEN.lock().unwrap().push(line.trim_end_matches(" HTTP/1.1").to_owned());
                if !line.starts_with("CONNECT ") {
                    continue;
                }
                let mut to = std::net::TcpStream::connect(server).unwrap();
                conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
                let (mut back, mut from) = (conn.try_clone().unwrap(), to.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = io::copy(&mut from, &mut back);
                    let _ = back.shutdown(std::net::Shutdown::Write);
                });
                std::thread::spawn(move || io::copy(&mut conn, &mut to).map(|_| to.shutdown(std::net::Shutdown::Write)));
            }
        });
        set_proxy_source(|| {
            let proxy = format!("http://127.0.0.1:{}", PROXY.get().unwrap());
            Proxies::new(&proxy, &proxy, "", false)
        });
        set_certificate_source(certificates);
        crate::insecure::set_insecure_registries(crate::insecure::InsecureRegistries::parse(&["known", "unknown", "broken"].map(|n| format!("{n}.example:5000"))).unwrap());
        let seen = || std::mem::take(&mut *SEEN.lock().unwrap());

        let client = Client::new();
        let base = client.base_of("known.example:5000").unwrap();
        assert_eq!(base, "https://known.example:5000");
        assert_eq!(client.send("known.example:5000", Request::get(format!("{base}/v2/"))).unwrap().text(10).unwrap(), "hi");
        assert_eq!(seen(), ["CONNECT known.example:5000"; 2]);

        // Without one it is refused, and that is what a person reads.
        let base = client.base_of("unknown.example:5000").unwrap();
        let Err(refused) = client.send("unknown.example:5000", Request::get(format!("{base}/v2/"))) else { panic!("it asks for none") };
        assert!(refused.to_string().ends_with("remote error: tls: certificate required"), "{refused}");
        assert_eq!(seen(), ["CONNECT unknown.example:5000"; 2]);

        // As with any other registry whose certificates cannot be read.
        let base = client.base_of("broken.example:5000").unwrap();
        let Err(broken) = client.send("broken.example:5000", Request::get(format!("{base}/v2/"))) else { panic!("they were left out") };
        assert_eq!(broken.to_string(), "missing key client.key");
        assert_eq!(seen(), [""; 0]);
    }
}
