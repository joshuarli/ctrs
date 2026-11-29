//! Which engine a command talks to: Docker CLI 29.10's `resolveContextName`
//! order, `currentContext` in `config.json` included, except that the
//! default context's endpoint is the ctrs socket when neither `-H` nor
//! `DOCKER_HOST` names one. Hosts are Unix sockets, TCP (with Docker's TLS
//! options) or `ssh://` hosts reached through Docker's connection helper.

use std::io;
use std::path::Path;
use std::path::PathBuf;

use ctrs_image::http_client::ClientIdentity;
use ctrs_image::http_client::TlsConnector;
use ctrs_image::http_client::TlsSettings;
use ctrs_image::http_client::TlsVerification;

use super::context_store::Store;
use super::gourl;
use super::Environment;
use super::Failure;
use super::GlobalOptions;

/// Docker's built-in default host, used where Docker's own rules pick it
/// (an empty `-H`, `unix://` with no path, a stored context without a host).
pub const DOCKER_DEFAULT_SOCKET: &str = "/var/run/docker.sock";

/// Docker's default host when TLS is on (`defaultTLSHost`).
const DOCKER_DEFAULT_TLS_HOST: &str = "tcp://localhost:2376";

/// The name of the virtual context that stands for the default endpoint.
pub const DEFAULT_CONTEXT: &str = "default";

/// The context store's name for the engine endpoint's TLS files.
const DOCKER_ENDPOINT: &str = "docker";

/// What selected the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The default context with no host given: the ctrs engine's socket.
    CtrsDefault,
    /// `-H`/`--host`.
    HostFlag,
    /// `DOCKER_HOST`.
    DockerHost,
    /// A stored context, by `--context`, `DOCKER_CONTEXT` or
    /// `currentContext`.
    Context(String),
}

/// A resolved engine endpoint. Resolving reads no file and opens no
/// connection; [`Endpoint::address`] and [`Endpoint::tls_material`] read
/// what the client needs when it is made, as Docker's `initialize` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The host as Docker names it in errors and as a child process
    /// receives it in `DOCKER_HOST`: `unix:///path`, `tcp://host:port`,
    /// `ssh://…`.
    pub host: String,
    pub source: Source,
    /// The context name Docker would report: `default` unless a stored
    /// context was used.
    pub context: String,
    tls: TlsSource,
}

/// Where the TLS material of an endpoint comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TlsSource {
    /// No TLS option is set for the default context.
    Off,
    /// The default context's options: the files to read, a file Docker
    /// leaves out being `None`, and whether the server is verified.
    Files { ca: Option<PathBuf>, cert: Option<PathBuf>, key: Option<PathBuf>, verify: bool },
    /// A stored context's TLS files, and its `SkipTLSVerify`.
    Context { name: String, skip_verify: bool },
}

/// Where an endpoint's requests go: moby's `ParseHostURL` of its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    Unix(PathBuf),
    /// `address` is `host:port` as the host names it; `base_path` comes
    /// before each request's path.
    Tcp { address: String, base_path: String },
    /// An `ssh://` host, for the connection helper.
    Ssh(String),
}

/// Docker's `TLSData` and `SkipTLSVerify`: the PEM files an endpoint's TLS
/// uses, as read when the endpoint is resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TlsMaterial {
    data: Option<TlsData>,
    skip_verify: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TlsData {
    ca: Option<Vec<u8>>,
    cert: Option<Vec<u8>>,
    key: Option<Vec<u8>>,
}

/// Resolves the endpoint for `globals`. `current_context` is
/// `config.json`'s `currentContext`; it selects only when no option or
/// variable does, as in Docker, and a context it names that does not exist
/// fails with Docker's error. `ctrs_socket` supplies the default context's
/// endpoint and is called only when that context is selected with no host.
/// Errors carry Docker's text (`Failed to initialize: ...` included) and
/// status 1.
pub fn resolve(globals: &GlobalOptions, env: &Environment, config_dir: &Path, current_context: Option<&str>, ctrs_socket: impl FnOnce() -> io::Result<PathBuf>) -> Result<Endpoint, Failure> {
    if globals.context.is_some() && globals.host.is_some() {
        return Err(Failure::general("conflicting options: cannot specify both --host and --context"));
    }
    let context = match (&globals.context, &globals.host, env.get("DOCKER_HOST"), env.get("DOCKER_CONTEXT")) {
        (Some(name), _, _, _) => Some(name.clone()),
        (None, Some(_), _, _) | (None, None, Some(_), _) => None,
        (None, None, None, Some(name)) => Some(name.to_owned()),
        (None, None, None, None) => current_context.filter(|name| !name.is_empty()).map(str::to_owned),
    };
    let endpoint = match context {
        Some(name) if name != DEFAULT_CONTEXT => from_context(&name, config_dir)?,
        _ => default_endpoint(globals, env, ctrs_socket)?,
    };
    if let Some(scheme) = ["fd", "npipe"].into_iter().find(|s| endpoint.host.starts_with(&format!("{s}://"))) {
        return Err(Failure::general(format!("ctrs client: {scheme}:// endpoints are not supported, only unix://, tcp:// and ssh:// ({})", endpoint.host)));
    }
    Ok(endpoint)
}

/// `SetDefaultOptions` and `resolveDefaultDockerEndpoint`'s TLS options:
/// TLS is on with `--tls` (default `DOCKER_TLS`), with `--tlsverify` given
/// at all, or when verification is on (default `DOCKER_TLS_VERIFY`). The
/// files are in `DOCKER_CERT_PATH`, else the configuration directory the
/// environment names (`--config` does not move them); a certificate or key
/// whose flag was not given and whose default file does not exist is left
/// out, while the CA file is always read.
fn default_tls(globals: &GlobalOptions, env: &Environment) -> TlsSource {
    let verify = globals.tls_verify.unwrap_or_else(|| env.get_os("DOCKER_TLS_VERIFY").is_some());
    let tls = globals.tls.unwrap_or_else(|| env.get_os("DOCKER_TLS").is_some());
    if !(tls || verify || globals.tls_verify.is_some()) {
        return TlsSource::Off;
    }
    let dir = match env.get_os("DOCKER_CERT_PATH") {
        Some(dir) => PathBuf::from(dir),
        None => match env.get_os("DOCKER_CONFIG") {
            Some(dir) => PathBuf::from(dir),
            None => super::home_dir(env).join(".docker"),
        },
    };
    let given = |flag: &Option<String>| flag.as_ref().map(|path| (!path.is_empty()).then(|| PathBuf::from(path)));
    let optional = |flag: &Option<String>, name: &str| {
        given(flag).unwrap_or_else(|| {
            let path = dir.join(name);
            match std::fs::metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                _ => Some(path),
            }
        })
    };
    TlsSource::Files { ca: given(&globals.tls_ca_cert).unwrap_or_else(|| Some(dir.join("ca.pem"))), cert: optional(&globals.tls_cert, "cert.pem"), key: optional(&globals.tls_key, "key.pem"), verify }
}

fn default_endpoint(globals: &GlobalOptions, env: &Environment, ctrs_socket: impl FnOnce() -> io::Result<PathBuf>) -> Result<Endpoint, Failure> {
    let tls = default_tls(globals, env);
    let (raw, source) = match (&globals.host, env.get("DOCKER_HOST")) {
        (Some(host), _) => (host.clone(), Source::HostFlag),
        (None, Some(host)) => (host.to_owned(), Source::DockerHost),
        (None, None) => {
            let socket = ctrs_socket().map_err(|e| initialize(&format!("unable to resolve docker endpoint: {e}")))?;
            return Ok(Endpoint { host: format!("unix://{}", socket.display()), source: Source::CtrsDefault, context: DEFAULT_CONTEXT.to_owned(), tls });
        }
    };
    let host = parse_host(tls != TlsSource::Off, &raw).map_err(|e| initialize(&format!("unable to resolve docker endpoint: {e}")))?;
    Ok(Endpoint { host, source, context: DEFAULT_CONTEXT.to_owned(), tls })
}

fn from_context(name: &str, config_dir: &Path) -> Result<Endpoint, Failure> {
    let unresolved = |detail: String| initialize(&format!("unable to resolve docker endpoint: {detail}"));
    let meta = Store::new(config_dir).get(name).map_err(|e| unresolved(e.message))?;
    let docker = meta.docker().map_err(unresolved)?;
    let host = if docker.host.is_empty() { format!("unix://{DOCKER_DEFAULT_SOCKET}") } else { docker.host };
    Ok(Endpoint { host, source: Source::Context(name.to_owned()), context: name.to_owned(), tls: TlsSource::Context { name: name.to_owned(), skip_verify: docker.skip_tls_verify } })
}

fn initialize(detail: &str) -> Failure {
    Failure::initialize(detail)
}

impl Endpoint {
    /// moby's `ParseHostURL`, or the connection helper's URL.
    ///
    /// # Errors
    ///
    /// Docker's text for a host the client cannot use.
    pub fn address(&self) -> Result<Address, String> {
        let unparsable = || format!("unable to parse docker host `{}`", self.host);
        let (proto, addr) = self.host.split_once("://").filter(|(_, addr)| !addr.is_empty()).ok_or_else(unparsable)?;
        match proto {
            "unix" => Ok(Address::Unix(PathBuf::from(addr))),
            "tcp" => {
                let url = gourl::Url::parse(&format!("tcp://{addr}"))?;
                Ok(Address::Tcp { address: url.host, base_path: url.path })
            }
            "ssh" => Ok(Address::Ssh(self.host.clone())),
            other => Err(format!("ctrs client: {other}:// endpoints are not supported, only unix://, tcp:// and ssh:// ({})", self.host)),
        }
    }

    /// The TLS files Docker reads when it resolves the endpoint, read now:
    /// the default context's from its options, a stored context's from the
    /// store. Read for any host, as Docker reads them, though only a TCP
    /// host uses them.
    ///
    /// # Errors
    ///
    /// Docker's text for a file that cannot be read.
    pub fn tls_material(&self, config_dir: &Path) -> Result<TlsMaterial, String> {
        match &self.tls {
            TlsSource::Off => Ok(TlsMaterial::default()),
            TlsSource::Files { ca, cert, key, verify } => {
                let read = |path: &Option<PathBuf>| path.as_deref().map(read_file).transpose();
                let data = TlsData { ca: read(ca)?, cert: read(cert)?, key: read(key)? };
                let any = data.ca.is_some() || data.cert.is_some() || data.key.is_some();
                Ok(TlsMaterial { data: any.then_some(data), skip_verify: !verify })
            }
            TlsSource::Context { name, skip_verify } => Ok(TlsMaterial { data: context_tls(name, config_dir)?, skip_verify: *skip_verify }),
        }
    }
}

/// `Endpoint.ClientOpts` as `context create` and `update` run it to check
/// a Docker endpoint before writing it: an `ssh://` host's URL, and for a
/// host that is not a socket its TLS material, `files` being the TLS files
/// by name (`ca.pem`, `cert.pem`, `key.pem`).
///
/// # Errors
///
/// Docker's text for a URL or TLS material its client would refuse.
pub fn check_options(host: &str, skip_verify: bool, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    if host.is_empty() {
        return Ok(());
    }
    gourl::Url::parse(host)?;
    let proto = host.split_once("://").map_or("", |(proto, _)| proto);
    if proto == "ssh" {
        return super::ssh::Command::ssh(&super::ssh::parse(host)?).map(|_| ());
    }
    if matches!(proto, "unix" | "npipe" | "fd") {
        return Ok(());
    }
    let file = |name: &str| files.iter().find(|(n, _)| n == name).map(|(_, data)| data.clone());
    let data = TlsData { ca: file("ca.pem"), cert: file("cert.pem"), key: file("key.pem") };
    let any = data.ca.is_some() || data.cert.is_some() || data.key.is_some();
    TlsMaterial { data: any.then_some(data), skip_verify }.connector().map(|_| ())
}

/// `os.ReadFile`'s `*PathError` text.
fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| {
        let op = if e.raw_os_error() == Some(libc::EISDIR) { "read" } else { "open" };
        format!("{op} {}: {}", path.display(), super::errno_text(&e))
    })
}

/// `context.LoadTLSData` for the engine endpoint: its `ca.pem`, `cert.pem`
/// and `key.pem`, a warning for any other file, nothing when the context
/// has no TLS files for it.
fn context_tls(name: &str, config_dir: &Path) -> Result<Option<TlsData>, String> {
    let store = Store::new(config_dir);
    let endpoints = store.tls_files(name).map_err(|e| format!("failed to retrieve TLS files for context {}: {e}", super::template::go_quote(name)))?;
    let Some((_, files)) = endpoints.into_iter().find(|(endpoint, _)| endpoint == DOCKER_ENDPOINT) else { return Ok(None) };
    let mut data = TlsData::default();
    for file in files {
        let path = store.tls_dir(name).join(DOCKER_ENDPOINT).join(&file);
        let bytes = std::fs::read(&path).map_err(|e| {
            let detail = if e.kind() == io::ErrorKind::NotFound {
                format!("TLS data for {name}/{DOCKER_ENDPOINT}/{file} does not exist")
            } else {
                format!("failed to read TLS data for endpoint {DOCKER_ENDPOINT}: open {}: {}", path.display(), super::errno_text(&e))
            };
            format!("failed to retrieve TLS data ({file}) for context {}: {detail}", super::template::go_quote(name))
        })?;
        match file.as_str() {
            "ca.pem" => data.ca = Some(bytes),
            "cert.pem" => data.cert = Some(bytes),
            "key.pem" => data.key = Some(bytes),
            other => super::log::warn(&format!("unknown file in context {name} TLS bundle: {other}"), &[]),
        }
    }
    Ok(Some(data))
}

impl TlsMaterial {
    /// `Endpoint.tlsConfig` for a TCP host: no TLS without TLS data unless
    /// verification is skipped; the CA alone as the roots when there is one,
    /// else the platform's; the certificate and key as the client's
    /// identity when there are both.
    ///
    /// # Errors
    ///
    /// Docker's text for a CA, certificate or key it refuses.
    pub fn connector(&self) -> Result<Option<TlsConnector>, String> {
        if self.data.is_none() && !self.skip_verify {
            return Ok(None);
        }
        let mut settings = TlsSettings::default();
        let data = self.data.clone().unwrap_or_default();
        if let Some(ca) = &data.ca {
            if !settings.append_roots_pem(ca) {
                return Err("failed to retrieve context tls info: ca.pem seems invalid".to_owned());
            }
            settings.verification = TlsVerification::OwnRoots;
        }
        if let (Some(cert), Some(key)) = (&data.cert, &data.key) {
            match first_pem_block(key) {
                None => return Err("no valid private key found".to_owned()),
                Some(PemBlock { encrypted: true }) => return Err("private key is encrypted - support for encrypted private keys has been removed, see https://docs.docker.com/go/deprecated/".to_owned()),
                Some(PemBlock { encrypted: false }) => {}
            }
            let identity = ClientIdentity::from_pem(cert, key).map_err(|e| format!("failed to retrieve context tls info: {}", super::certs::key_pair_text(&e)))?;
            settings.add_identity(identity);
        }
        if self.skip_verify {
            settings.verification = TlsVerification::Skip;
        }
        TlsConnector::new(&settings).map(Some)
    }
}

/// What `pem.Decode` finds first: whether the block is encrypted, as
/// `x509.IsEncryptedPEMBlock` reads its `DEK-Info` header.
struct PemBlock {
    encrypted: bool,
}

/// `pem.Decode`'s first block: a `-----BEGIN TYPE-----` line, header lines,
/// a body that decodes as base64, and the matching `-----END TYPE-----`.
fn first_pem_block(data: &[u8]) -> Option<PemBlock> {
    let text = String::from_utf8_lossy(data);
    let mut rest = text.as_ref();
    loop {
        let start = if rest.starts_with("-----BEGIN ") { 0 } else { rest.find("\n-----BEGIN ")? + 1 };
        let after = &rest[start + "-----BEGIN ".len()..];
        let (type_line, body) = after.split_once('\n').unwrap_or((after, ""));
        rest = body;
        let Some(kind) = type_line.trim_end_matches('\r').strip_suffix("-----") else { continue };
        let mut lines = body.split_inclusive('\n');
        let mut encrypted = false;
        let mut consumed = 0;
        for line in lines.by_ref() {
            let Some((key, _)) = line.split_once(':') else { break };
            encrypted |= key.trim() == "DEK-Info";
            consumed += line.len();
        }
        let content = &body[consumed..];
        let end_marker = format!("-----END {kind}-----");
        let Some(end) = content.find(&end_marker) else { continue };
        let encoded: String = content[..end].chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
        if super::base64::decode(&encoded).is_ok() {
            return Some(PemBlock { encrypted });
        }
    }
}

/// Docker's `opts.ParseHost` for a client: the canonical `scheme://address`
/// or Docker's error text. An empty value is Docker's default host, the TLS
/// one when TLS is on.
pub fn parse_host(default_to_tls: bool, value: &str) -> Result<String, String> {
    let host = value.trim();
    if host.is_empty() {
        return Ok(if default_to_tls { DOCKER_DEFAULT_TLS_HOST.to_owned() } else { format!("unix://{DOCKER_DEFAULT_SOCKET}") });
    }
    let (proto, addr) = match host.split_once("://") {
        Some((proto, addr)) => (proto, addr),
        None => ("tcp", host),
    };
    match proto {
        "unix" => {
            if addr.contains("://") {
                return Err(format!("invalid proto, expected unix: {addr}"));
            }
            Ok(format!("unix://{}", if addr.is_empty() { DOCKER_DEFAULT_SOCKET } else { addr }))
        }
        "tcp" => parse_tcp_addr(addr),
        "npipe" | "fd" | "ssh" => Ok(host.to_owned()),
        _ => Err(format!("invalid bind address format: {host}")),
    }
}

/// `opts.ParseTCPAddr` with Docker's default `tcp://localhost:2375`.
fn parse_tcp_addr(try_addr: &str) -> Result<String, String> {
    const DEFAULT_HOST: &str = "localhost";
    const DEFAULT_PORT: &str = "2375";
    if try_addr.is_empty() || try_addr == "tcp://" {
        return Ok(format!("tcp://{DEFAULT_HOST}:{DEFAULT_PORT}"));
    }
    let addr = try_addr.strip_prefix("tcp://").unwrap_or(try_addr);
    if addr.contains("://") || addr.is_empty() {
        return Err(format!("invalid proto, expected tcp: {try_addr}"));
    }
    let mut addr = addr.to_owned();
    if addr.ends_with("]:") {
        addr.push_str(DEFAULT_PORT);
    }
    let url = gourl::Url::parse(&format!("tcp://{addr}"))?;
    let joined = gourl::net_join_host_port(&url.host, DEFAULT_PORT);
    let (host, port) = gourl::net_split_host_port(&url.host).or_else(|| gourl::net_split_host_port(&joined)).ok_or_else(|| format!("invalid bind address format: {try_addr}"))?;
    let host = if host.is_empty() { DEFAULT_HOST } else { host };
    let port = if port.is_empty() { DEFAULT_PORT } else { port };
    Ok(format!("tcp://{}{}", gourl::net_join_host_port(host, port), url.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Environment {
        Environment::from_pairs(vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())))
    }

    fn ctrs() -> io::Result<PathBuf> {
        Ok(PathBuf::from("/ctrs/run/docker.sock"))
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ctrs-client-endpoint-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn store_context(config: &Path, name: &str, body: &str) {
        let dir = config.join("contexts/meta").join(super::super::context_store::id(name));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), body).unwrap();
    }

    #[test]
    fn precedence_follows_docker_with_the_ctrs_default() {
        let config = scratch("precedence");
        store_context(&config, "local", r#"{"Name":"local","Endpoints":{"docker":{"Host":"unix:///ctx.sock"}}}"#);
        let none = GlobalOptions::default();
        let host = GlobalOptions { host: Some("unix:///flag.sock".into()), ..Default::default() };
        let context = GlobalOptions { context: Some("local".into()), ..Default::default() };
        let resolved = |g: &GlobalOptions, e: &Environment| resolve(g, e, &config, None, ctrs).map(|e| (e.host, e.source));
        assert_eq!(resolved(&none, &env(&[])).unwrap(), ("unix:///ctrs/run/docker.sock".into(), Source::CtrsDefault));
        assert_eq!(resolved(&host, &env(&[("DOCKER_HOST", "unix:///env.sock")])).unwrap(), ("unix:///flag.sock".into(), Source::HostFlag));
        assert_eq!(resolved(&none, &env(&[("DOCKER_HOST", "unix:///env.sock"), ("DOCKER_CONTEXT", "local")])).unwrap(), ("unix:///env.sock".into(), Source::DockerHost));
        assert_eq!(resolved(&none, &env(&[("DOCKER_CONTEXT", "local")])).unwrap(), ("unix:///ctx.sock".into(), Source::Context("local".into())));
        assert_eq!(resolved(&context, &env(&[("DOCKER_HOST", "unix:///env.sock")])).unwrap(), ("unix:///ctx.sock".into(), Source::Context("local".into())));
        let default = GlobalOptions { context: Some("default".into()), ..Default::default() };
        assert_eq!(resolved(&default, &env(&[])).unwrap().1, Source::CtrsDefault);
        assert_eq!(resolved(&default, &env(&[("DOCKER_HOST", "unix:///env.sock")])).unwrap().1, Source::DockerHost);
        assert_eq!(resolved(&none, &env(&[("DOCKER_HOST", ""), ("DOCKER_CONTEXT", "")])).unwrap().1, Source::CtrsDefault);
        let both = GlobalOptions { host: Some("unix:///a".into()), context: Some("local".into()), ..Default::default() };
        assert_eq!(resolve(&both, &env(&[]), &config, None, ctrs).unwrap_err().message, "conflicting options: cannot specify both --host and --context");
        let current = |g: &GlobalOptions, e: &Environment, name: &str| resolve(g, e, &config, Some(name), ctrs).map(|e| (e.host, e.source));
        assert_eq!(current(&none, &env(&[]), "local").unwrap(), ("unix:///ctx.sock".into(), Source::Context("local".into())), "currentContext selects when nothing else does");
        assert_eq!(current(&none, &env(&[("DOCKER_CONTEXT", "default")]), "local").unwrap().1, Source::CtrsDefault, "DOCKER_CONTEXT comes first");
        assert_eq!(current(&none, &env(&[("DOCKER_HOST", "unix:///env.sock")]), "local").unwrap().1, Source::DockerHost);
        assert_eq!(current(&host, &env(&[]), "local").unwrap().1, Source::HostFlag);
        assert_eq!(current(&context, &env(&[]), "c10-nosuch").unwrap().1, Source::Context("local".into()), "--context comes first");
        assert_eq!(current(&none, &env(&[]), "default").unwrap().1, Source::CtrsDefault);
        assert_eq!(current(&none, &env(&[]), "").unwrap().1, Source::CtrsDefault, "an empty currentContext is the default context");
        assert!(current(&none, &env(&[]), "c10-nosuch").unwrap_err().message.contains("context \"c10-nosuch\": context not found"), "an unknown currentContext fails as in Docker");
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn hosts_parse_as_docker_parses_them() {
        let config = scratch("parse");
        let with_host = |h: &str| resolve(&GlobalOptions { host: Some(h.into()), ..Default::default() }, &env(&[]), &config, None, ctrs);
        assert_eq!(with_host("").unwrap().host, "unix:///var/run/docker.sock");
        assert_eq!(with_host("unix://").unwrap().host, "unix:///var/run/docker.sock");
        assert_eq!(with_host("foo://bar").unwrap_err().message, "Failed to initialize: unable to resolve docker endpoint: invalid bind address format: foo://bar");
        assert_eq!(with_host("/tmp/x.sock").unwrap().host, "tcp://localhost:2375/tmp/x.sock");
        assert_eq!(with_host("ssh://me@host").unwrap().host, "ssh://me@host");
        assert!(with_host("fd://3").unwrap_err().message.starts_with("ctrs client: fd:// endpoints are not supported"));
        let tls = GlobalOptions { host: Some(String::new()), tls: Some(true), tls_ca_cert: Some(String::new()), ..Default::default() };
        assert_eq!(resolve(&tls, &env(&[]), &config, None, ctrs).unwrap().host, "tcp://localhost:2376", "an empty host with TLS is Docker's TLS default");
        let no_host = resolve(&GlobalOptions { tls: Some(true), ..Default::default() }, &env(&[]), &config, None, ctrs).unwrap();
        assert_eq!((no_host.host.as_str(), no_host.source), ("unix:///ctrs/run/docker.sock", Source::CtrsDefault), "with TLS on and no host the ctrs socket stays the default, where Docker would use its TLS default");
        for (given, parsed) in [("tcp://", "tcp://localhost:2375"), ("tcp://:2999", "tcp://localhost:2999"), ("tcp://[::1]:", "tcp://[::1]:2375"), ("127.0.0.1:1", "tcp://127.0.0.1:1"), ("tcp://h:1/base", "tcp://h:1/base")] {
            assert_eq!(parse_host(false, given).unwrap(), parsed, "{given}");
        }
        for (given, error) in [("tcp://[::1]", "invalid bind address format: [::1]"), ("tcp://a:b:c", "parse \"tcp://a:b:c\": invalid port \":c\" after host"), ("tcp://h:1tcp://x", "invalid proto, expected tcp: h:1tcp://x")] {
            assert_eq!(parse_host(false, given).unwrap_err(), error, "{given}");
        }
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn addresses_are_mobys_host_urls() {
        let endpoint = |host: &str| Endpoint { host: host.to_owned(), source: Source::HostFlag, context: DEFAULT_CONTEXT.to_owned(), tls: TlsSource::Off };
        assert_eq!(endpoint("unix:///x.sock").address().unwrap(), Address::Unix(PathBuf::from("/x.sock")));
        assert_eq!(endpoint("tcp://h:1/base").address().unwrap(), Address::Tcp { address: "h:1".into(), base_path: "/base".into() });
        assert_eq!(endpoint("ssh://u@h").address().unwrap(), Address::Ssh("ssh://u@h".into()));
        assert_eq!(endpoint("tcp://").address().unwrap_err(), "unable to parse docker host `tcp://`");
    }

    #[test]
    fn tls_options_follow_dockers_defaults() {
        let dir = scratch("tls-defaults");
        std::fs::write(dir.join("cert.pem"), "x").unwrap();
        let cert_path = dir.display().to_string();
        let tls_of = |g: GlobalOptions, vars: &[(&str, &str)]| default_tls(&g, &env(vars));
        assert_eq!(tls_of(GlobalOptions::default(), &[]), TlsSource::Off);
        assert_eq!(tls_of(GlobalOptions::default(), &[("DOCKER_TLS", "0"), ("DOCKER_CERT_PATH", &cert_path)]), TlsSource::Files { ca: Some(dir.join("ca.pem")), cert: Some(dir.join("cert.pem")), key: None, verify: false }, "any DOCKER_TLS turns TLS on; a missing default key is left out");
        assert_eq!(tls_of(GlobalOptions { tls_verify: Some(false), ..Default::default() }, &[("DOCKER_CONFIG", &cert_path)]), TlsSource::Files { ca: Some(dir.join("ca.pem")), cert: Some(dir.join("cert.pem")), key: None, verify: false }, "--tlsverify=false turns TLS on, unverified");
        assert_eq!(tls_of(GlobalOptions { tls: Some(false), ..Default::default() }, &[("DOCKER_TLS", "1")]), TlsSource::Off, "--tls=false wins over DOCKER_TLS");
        let explicit = GlobalOptions { tls_ca_cert: Some(String::new()), tls_cert: Some("/c.pem".into()), tls_key: Some("/k.pem".into()), ..Default::default() };
        assert_eq!(tls_of(explicit, &[("DOCKER_TLS_VERIFY", "1")]), TlsSource::Files { ca: None, cert: Some(PathBuf::from("/c.pem")), key: Some(PathBuf::from("/k.pem")), verify: true }, "an empty --tlscacert reads no CA; given files are kept even if missing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_material_reads_and_refuses_as_docker_does() {
        let dir = scratch("tls-material");
        let source = |ca: &Path| TlsSource::Files { ca: Some(ca.to_owned()), cert: None, key: None, verify: true };
        let endpoint = |tls: TlsSource| Endpoint { host: "tcp://h:1".into(), source: Source::HostFlag, context: DEFAULT_CONTEXT.into(), tls };
        let missing = dir.join("ca.pem");
        assert_eq!(endpoint(source(&missing)).tls_material(&dir).unwrap_err(), format!("open {}: no such file or directory", missing.display()));
        assert_eq!(endpoint(source(&dir)).tls_material(&dir).unwrap_err(), format!("read {}: is a directory", dir.display()));
        std::fs::write(&missing, "not a certificate").unwrap();
        let material = endpoint(source(&missing)).tls_material(&dir).unwrap();
        assert_eq!(material.connector().unwrap_err(), "failed to retrieve context tls info: ca.pem seems invalid");
        let keyed = TlsMaterial { data: Some(TlsData { ca: None, cert: Some(b"c".to_vec()), key: Some(b"no pem here".to_vec()) }), skip_verify: true };
        assert_eq!(keyed.connector().unwrap_err(), "no valid private key found");
        let encrypted = b"-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\nAAAA\n-----END RSA PRIVATE KEY-----\n".to_vec();
        let keyed = TlsMaterial { data: Some(TlsData { ca: None, cert: Some(b"c".to_vec()), key: Some(encrypted) }), skip_verify: true };
        assert!(keyed.connector().unwrap_err().starts_with("private key is encrypted"));
        assert!(TlsMaterial::default().connector().unwrap().is_none(), "no TLS data and verification on is plain HTTP");
        assert!(TlsMaterial { data: None, skip_verify: true }.connector().unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_errors_use_docker_text() {
        let config = scratch("context-errors");
        let named = |n: &str| resolve(&GlobalOptions { context: Some(n.into()), ..Default::default() }, &env(&[]), &config, None, ctrs);
        let missing = named("nonexist").unwrap_err().message;
        assert!(missing.starts_with("Failed to initialize: unable to resolve docker endpoint: context \"nonexist\": context not found: open "), "{missing}");
        assert!(missing.ends_with("/contexts/meta/806fa28dc2ea0084c31fdd36efe5853804e8b573bae351792af8775cfd2af744/meta.json: no such file or directory"), "{missing}");
        store_context(&config, "noep", r#"{"Name":"noep","Endpoints":{}}"#);
        assert_eq!(named("noep").unwrap_err().message, "Failed to initialize: unable to resolve docker endpoint: cannot find docker endpoint in context");
        store_context(&config, "bad", "{\"Name\":\n");
        assert!(named("bad").unwrap_err().message.ends_with("meta.json: unexpected end of JSON input"));
        store_context(&config, "emptyhost", r#"{"Name":"emptyhost","Endpoints":{"docker":{"Host":""}}}"#);
        assert_eq!(named("emptyhost").unwrap().host, "unix:///var/run/docker.sock");
        store_context(&config, "remote", r#"{"Name":"remote","Endpoints":{"docker":{"Host":"tcp://10.0.0.1:2376","SkipTLSVerify":true}}}"#);
        let remote = named("remote").unwrap();
        assert_eq!(remote.address().unwrap(), Address::Tcp { address: "10.0.0.1:2376".into(), base_path: String::new() });
        assert_eq!(remote.tls_material(&config).unwrap(), TlsMaterial { data: None, skip_verify: true });
        let tls = config.join("contexts/tls").join(super::super::context_store::id("remote")).join("docker");
        std::fs::create_dir_all(&tls).unwrap();
        std::fs::write(tls.join("ca.pem"), "ca").unwrap();
        std::fs::write(tls.join("extra"), "?").unwrap();
        assert_eq!(remote.tls_material(&config).unwrap().data.unwrap().ca.as_deref(), Some(&b"ca"[..]));
        let _ = std::fs::remove_dir_all(&config);
    }
}
