//! Which engine a command talks to, decided as `docs/decisions.md`
//! (2026-11-28, `ctrs client` endpoint precedence) records: Docker 29.10's
//! order, except that nothing selected means the ctrs socket.

use std::io;
use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;

use super::Environment;
use super::Failure;
use super::GlobalOptions;

/// Docker's built-in default host, used where Docker's own rules pick it
/// (an empty `-H`, `unix://` with no path, a stored context without a host).
pub const DOCKER_DEFAULT_SOCKET: &str = "/var/run/docker.sock";

/// The name of the virtual context that stands for the default endpoint.
pub const DEFAULT_CONTEXT: &str = "default";

/// What selected the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Nothing was selected: the ctrs engine's socket.
    CtrsDefault,
    /// `-H`/`--host`.
    HostFlag,
    /// `DOCKER_HOST`.
    DockerHost,
    /// A stored context, by `--context` or `DOCKER_CONTEXT`.
    Context(String),
}

/// A resolved engine endpoint. Only Unix sockets resolve; every other
/// scheme fails in [`resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The `unix:///path` form, as Docker prints it in errors and as a
    /// child process would receive it in `DOCKER_HOST`.
    pub host: String,
    pub socket: PathBuf,
    pub source: Source,
    /// The context name Docker would report: `default` unless a stored
    /// context was used.
    pub context: String,
}

/// Resolves the endpoint for `globals`. `ctrs_socket` supplies the ctrs
/// default and is called only when nothing else is selected. Errors carry
/// Docker's text (`Failed to initialize: ...` included) and status 1.
pub fn resolve(globals: &GlobalOptions, env: &Environment, config_dir: &Path, ctrs_socket: impl FnOnce() -> io::Result<PathBuf>) -> Result<Endpoint, Failure> {
    if globals.context.is_some() && globals.host.is_some() {
        return Err(Failure::general("conflicting options: cannot specify both --host and --context"));
    }
    let context = match (&globals.context, &globals.host, env.get("DOCKER_HOST"), env.get("DOCKER_CONTEXT")) {
        (Some(name), _, _, _) => Some(name.clone()),
        (None, Some(_), _, _) | (None, None, Some(_), _) => None,
        (None, None, None, Some(name)) => Some(name.to_owned()),
        (None, None, None, None) => None,
    };
    match context {
        Some(name) if name != DEFAULT_CONTEXT => from_context(&name, config_dir),
        _ => default_endpoint(globals, env, ctrs_socket),
    }
}

fn default_endpoint(globals: &GlobalOptions, env: &Environment, ctrs_socket: impl FnOnce() -> io::Result<PathBuf>) -> Result<Endpoint, Failure> {
    let (raw, source) = match (&globals.host, env.get("DOCKER_HOST")) {
        (Some(host), _) => (host.clone(), Source::HostFlag),
        (None, Some(host)) => (host.to_owned(), Source::DockerHost),
        (None, None) => {
            let socket = ctrs_socket().map_err(|e| initialize(&format!("unable to resolve docker endpoint: {e}")))?;
            return Ok(Endpoint { host: format!("unix://{}", socket.display()), socket, source: Source::CtrsDefault, context: DEFAULT_CONTEXT.to_owned() });
        }
    };
    let host = parse_host(&raw).map_err(|e| initialize(&format!("unable to resolve docker endpoint: {e}")))?;
    unix_endpoint(host, source, DEFAULT_CONTEXT)
}

fn from_context(name: &str, config_dir: &Path) -> Result<Endpoint, Failure> {
    let id = hex(&sha2::Sha256::digest(name.as_bytes()));
    let file = config_dir.join("contexts").join("meta").join(id).join("meta.json");
    let unresolved = |detail: String| initialize(&format!("unable to resolve docker endpoint: {detail}"));
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(unresolved(format!("context \"{name}\": context not found: open {}: no such file or directory", file.display())));
        }
        Err(e) => return Err(unresolved(format!("context \"{name}\": open {}: {}", file.display(), super::errno_text(&e)))),
    };
    let meta: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| unresolved(format!("context \"{name}\": parsing {}: {}", file.display(), go_json_error(&e))))?;
    let Some(docker) = meta.get("Endpoints").and_then(|e| e.get("docker")) else {
        return Err(unresolved("cannot find docker endpoint in context".to_owned()));
    };
    let raw = match docker.get("Host") {
        None | Some(serde_json::Value::Null) => "",
        Some(serde_json::Value::String(host)) => host.as_str(),
        Some(_) => return Err(unresolved(format!("context \"{name}\": parsing {}: json: cannot unmarshal into Go struct field EndpointMeta.Host of type string", file.display()))),
    };
    let host = if raw.is_empty() { format!("unix://{DOCKER_DEFAULT_SOCKET}") } else { raw.to_owned() };
    unix_endpoint(host, Source::Context(name.to_owned()), name)
}

fn unix_endpoint(host: String, source: Source, context: &str) -> Result<Endpoint, Failure> {
    let Some(path) = host.strip_prefix("unix://") else {
        let scheme = host.split_once("://").map_or("tcp", |(scheme, _)| scheme);
        return Err(Failure::general(format!("ctrs client: {scheme}:// endpoints are not supported, only unix:// sockets ({host})")));
    };
    Ok(Endpoint { socket: PathBuf::from(path), host, source, context: context.to_owned() })
}

fn initialize(detail: &str) -> Failure {
    Failure::general(format!("Failed to initialize: {detail}"))
}

/// Docker's `opts.ParseHost` for a client: the canonical `scheme://address`
/// or Docker's error text.
pub fn parse_host(value: &str) -> Result<String, String> {
    let host = value.trim();
    if host.is_empty() {
        return Ok(format!("unix://{DOCKER_DEFAULT_SOCKET}"));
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
        "tcp" if addr.is_empty() || addr.starts_with('/') => Ok(format!("tcp://localhost:2375{addr}")),
        "tcp" => Ok(format!("tcp://{addr}")),
        "npipe" | "fd" | "ssh" => Ok(host.to_owned()),
        _ => Err(format!("invalid bind address format: {host}")),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The `encoding/json` wording for the errors a context file is likely to
/// have; other errors keep serde's text.
fn go_json_error(e: &serde_json::Error) -> String {
    if e.is_eof() { "unexpected end of JSON input".to_owned() } else { e.to_string() }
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
        let dir = config.join("contexts/meta").join(hex(&sha2::Sha256::digest(name.as_bytes())));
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
        let resolved = |g: &GlobalOptions, e: &Environment| resolve(g, e, &config, ctrs).map(|e| (e.host, e.source));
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
        assert_eq!(resolve(&both, &env(&[]), &config, ctrs).unwrap_err().message, "conflicting options: cannot specify both --host and --context");
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn docker_host_parsing_and_unsupported_schemes() {
        let config = scratch("parse");
        let with_host = |h: &str| resolve(&GlobalOptions { host: Some(h.into()), ..Default::default() }, &env(&[]), &config, ctrs);
        assert_eq!(with_host("").unwrap().host, "unix:///var/run/docker.sock");
        assert_eq!(with_host("unix://").unwrap().host, "unix:///var/run/docker.sock");
        assert_eq!(with_host("foo://bar").unwrap_err().message, "Failed to initialize: unable to resolve docker endpoint: invalid bind address format: foo://bar");
        assert_eq!(with_host("/tmp/x.sock").unwrap_err().message, "ctrs client: tcp:// endpoints are not supported, only unix:// sockets (tcp://localhost:2375/tmp/x.sock)");
        assert!(with_host("ssh://me@host").unwrap_err().message.starts_with("ctrs client: ssh:// endpoints are not supported"));
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn context_errors_use_docker_text() {
        let config = scratch("context-errors");
        let named = |n: &str| resolve(&GlobalOptions { context: Some(n.into()), ..Default::default() }, &env(&[]), &config, ctrs);
        let missing = named("nonexist").unwrap_err().message;
        assert!(missing.starts_with("Failed to initialize: unable to resolve docker endpoint: context \"nonexist\": context not found: open "), "{missing}");
        assert!(missing.ends_with("/contexts/meta/806fa28dc2ea0084c31fdd36efe5853804e8b573bae351792af8775cfd2af744/meta.json: no such file or directory"), "{missing}");
        store_context(&config, "noep", r#"{"Name":"noep","Endpoints":{}}"#);
        assert_eq!(named("noep").unwrap_err().message, "Failed to initialize: unable to resolve docker endpoint: cannot find docker endpoint in context");
        store_context(&config, "bad", "{\"Name\":\n");
        assert!(named("bad").unwrap_err().message.ends_with("meta.json: unexpected end of JSON input"));
        store_context(&config, "emptyhost", r#"{"Name":"emptyhost","Endpoints":{"docker":{"Host":""}}}"#);
        assert_eq!(named("emptyhost").unwrap().host, "unix:///var/run/docker.sock");
        store_context(&config, "remote", r#"{"Name":"remote","Endpoints":{"docker":{"Host":"tcp://10.0.0.1:2376"}}}"#);
        assert!(named("remote").unwrap_err().message.starts_with("ctrs client: tcp:// endpoints are not supported"));
        let _ = std::fs::remove_dir_all(&config);
    }
}
