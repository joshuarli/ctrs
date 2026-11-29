//! Registry credentials as Docker CLI 29.10.0 keeps them
//! (`cli/config/configfile`, `cli/config/credentials`,
//! `cli/config/memorystore`): `auths` in `config.json`, the
//! `docker-credential-*` helper protocol for `credsStore` and
//! `credHelpers`, and `DOCKER_AUTH_CONFIG`.
//!
//! One deliberate difference: a write changes only the credential entry
//! (and the `credsStore` it was stored through) and keeps every other key
//! and value of `config.json` as it was. Docker rewrites the whole file
//! from its Go type, which drops keys it does not know.

use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

use super::base64;
use super::base64::Alphabet;
use super::configfile;
use super::value::Value;
use super::Cli;
use super::Failure;

/// The key Docker Hub's credentials are stored under.
pub const INDEX_SERVER: &str = "https://index.docker.io/v1/";

/// `registry.AuthConfig`: what a store holds for one registry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthConfig {
    pub username: String,
    pub password: String,
    pub auth: String,
    pub server_address: String,
    pub identity_token: String,
    pub registry_token: String,
}

impl AuthConfig {
    /// `json.Marshal(registry.AuthConfig)`: every field is `omitempty`.
    pub fn json(&self) -> String {
        let mut out = String::from("{");
        for (key, value) in [("username", &self.username), ("password", &self.password), ("auth", &self.auth), ("serveraddress", &self.server_address), ("identitytoken", &self.identity_token), ("registrytoken", &self.registry_token)] {
            if value.is_empty() {
                continue;
            }
            if out.len() > 1 {
                out.push(',');
            }
            super::value::json_string(&mut out, key, true);
            out.push(':');
            super::value::json_string(&mut out, value, true);
        }
        out.push('}');
        out
    }

    /// The `X-Registry-Auth` header: the JSON in URL-safe base64.
    pub fn header(&self) -> String {
        base64::encode(self.json().as_bytes(), Alphabet::UrlSafe)
    }

    fn redacted(&self) -> AuthConfig {
        AuthConfig { username: String::new(), password: String::new(), identity_token: String::new(), ..self.clone() }
    }
}

/// `config.json`, read keeping its members and their order so that a write
/// changes only what it means to. Reads see the fields as Go decodes them
/// ([`configfile::decode`]); a write replaces every member that decodes into
/// the field it changes with one member of the field's JSON name.
pub struct ConfigDoc {
    path: PathBuf,
    root: Vec<(String, Value)>,
    /// The file exists and is not a JSON object: writes are refused rather
    /// than replacing it.
    unreadable: Option<String>,
    /// A value of the file has the wrong JSON kind for its field.
    mistyped: bool,
}

/// A `config.json` string, as Go decodes one into a `string` field: any
/// other kind leaves the field empty (and `config.json`'s loader warns).
fn go_string(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.clone()),
        _ => None,
    }
}

/// Docker decides once, when it first reads `config.json`, whether a
/// file with no credentials uses the platform's helper
/// (`LoadDefaultConfigFile`); the choice then lives in its in-memory
/// config and is written with any save.
static DEFAULT_STORE: OnceLock<Option<String>> = OnceLock::new();

impl ConfigDoc {
    /// The config as Docker holds it: the file, with the default
    /// credential store when the file names no credentials.
    pub fn load_for(cli: &Cli) -> ConfigDoc {
        let mut doc = ConfigDoc::load(&cli.config_dir);
        let decided = DEFAULT_STORE.get_or_init(|| if doc.contains_auth() { None } else { detect_default_store(cli) });
        if let Some(store) = decided
            && doc.text("credsStore").is_none()
        {
            doc.set("credsStore", Value::str(store.clone()));
        }
        doc
    }

    pub fn load(config_dir: &Path) -> ConfigDoc {
        let path = config_dir.join("config.json");
        let mut doc = ConfigDoc { path, root: Vec::new(), unreadable: None, mistyped: false };
        let bytes = match std::fs::read(&doc.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return doc,
            Err(e) => {
                doc.unreadable = Some(super::errno_text(&e));
                return doc;
            }
        };
        match super::value::decode_members(&bytes) {
            Ok((Value::Map(entries), end)) => {
                doc.mistyped = configfile::type_error(&entries).is_some();
                doc.root = entries;
                if bytes[end..].iter().any(|b| !b" \t\r\n".contains(b)) {
                    doc.unreadable = Some("data follows the JSON object".to_owned());
                }
            }
            Ok((Value::Nil, _)) | Err(super::value::DecodeError::Eof) => {}
            Ok(_) => doc.unreadable = Some("not a JSON object".to_owned()),
            Err(e) => doc.unreadable = Some(e.text()),
        }
        doc
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The field of JSON name `name`, as Go decodes the file.
    fn get(&self, name: &str) -> Option<Value> {
        configfile::decode(&self.root).into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    fn text(&self, name: &str) -> Option<String> {
        self.get(name).as_ref().and_then(go_string).filter(|s| !s.is_empty())
    }

    /// The `auths` entries, decoded as `LoadFromReader` decodes them. An
    /// entry whose `auth` does not decode stops Docker's loop before it
    /// clears that `auth` and sets the entry's address, so it stays as
    /// the file has it; the other entries read as decoded. A value of the
    /// wrong kind anywhere in the file stops `LoadFromReader` before that
    /// loop, so then every entry stays as the file has it.
    fn auths(&self) -> Vec<(String, AuthConfig)> {
        let Some(Value::Map(entries)) = self.get("auths") else { return Vec::new() };
        entries
            .into_iter()
            .map(|(key, entry)| {
                let field = |name: &str| entry.get(name).and_then(go_string).unwrap_or_default();
                let mut auth = AuthConfig { username: field("username"), password: field("password"), server_address: key.clone(), identity_token: field("identitytoken"), registry_token: field("registrytoken"), auth: String::new() };
                let encoded = field("auth");
                if self.mistyped {
                    auth.auth = encoded;
                    auth.server_address = field("serveraddress");
                } else if !encoded.is_empty() {
                    match decode_auth_checked(&encoded) {
                        Ok((user, pass)) => {
                            auth.username = user;
                            auth.password = pass;
                        }
                        Err(_) => {
                            auth.auth = encoded;
                            auth.server_address = field("serveraddress");
                        }
                    }
                }
                (key, auth)
            })
            .collect()
    }

    fn cred_helper(&self, key: &str) -> Option<String> {
        let Some(Value::Map(helpers)) = self.get("credHelpers") else { return None };
        helpers.iter().find(|(k, _)| k == key).and_then(|(_, v)| go_string(v))
    }

    /// `ContainsAuth`.
    fn contains_auth(&self) -> bool {
        self.text("credsStore").is_some() || matches!(self.get("credHelpers"), Some(Value::Map(m)) if !m.is_empty()) || !self.auths().is_empty()
    }

    /// Sets the field `name` to `value`, in the place of the first member
    /// that decodes into it, which it replaces with all the others.
    fn set(&mut self, name: &str, value: Value) {
        match self.root.iter().position(|(k, _)| configfile::names_field(k, name)) {
            Some(first) => {
                self.root.retain(|(k, _)| !configfile::names_field(k, name));
                self.root.insert(first, (name.to_owned(), value));
            }
            None => self.root.push((name.to_owned(), value)),
        }
    }

    /// The `auths` entries as the file holds them, every member that decodes
    /// into `auths` merged into one.
    fn auths_mut(&mut self) -> &mut Vec<(String, Value)> {
        let merged = configfile::raw_map(&self.root, "auths");
        self.set("auths", Value::Map(merged));
        match self.root.iter_mut().find(|(k, _)| k == "auths") {
            Some((_, Value::Map(entries))) => entries,
            _ => unreachable!("auths was made a map above"),
        }
    }

    /// Writes `currentContext`, or removes it for the default context.
    pub fn set_current_context(&mut self, name: &str) {
        if name.is_empty() {
            self.root.retain(|(k, _)| !configfile::names_field(k, "currentContext"));
        } else {
            self.set("currentContext", Value::str(name));
        }
    }

    pub fn current_context(&self) -> String {
        self.text("currentContext").unwrap_or_default()
    }

    /// `ConfigFile.Save`: a temporary file beside the target, the target's
    /// permissions, then a rename over the file a symlink names. The JSON
    /// is indented with tabs, as Docker writes it.
    pub fn save(&self) -> Result<(), String> {
        if let Some(why) = &self.unreadable {
            return Err(format!("{} is not valid JSON ({why}); ctrs client does not overwrite it", self.path.display()));
        }
        let dir = self.path.parent().unwrap_or(Path::new("."));
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| super::errno_text(&e))?;
        }
        let target = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let json = Value::Map(self.root.clone()).to_json();
        let data = super::value::indent(json.as_bytes(), "\t");
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let mut temp = dir.join(format!(".config.json.{}.{stamp}", std::process::id()));
        let write = |temp: &mut PathBuf| -> std::io::Result<()> {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opened = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&*temp);
            for attempt in 0..16 {
                match &opened {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        *temp = dir.join(format!(".config.json.{}.{stamp}.{attempt}", std::process::id()));
                        opened = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&*temp);
                    }
                    _ => break,
                }
            }
            let mut file = opened?;
            file.write_all(&data)?;
            file.sync_all()?;
            if let Ok(meta) = std::fs::metadata(&target) {
                std::fs::set_permissions(&temp, meta.permissions())?;
            }
            std::fs::rename(&*temp, &target)
        };
        write(&mut temp).map_err(|e| {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                let _ = std::fs::remove_file(&temp);
            }
            super::errno_text(&e)
        })
    }
}

/// Where a registry's credentials live (`GetCredentialsStore`).
struct Store {
    helper: Option<String>,
    /// `DOCKER_AUTH_CONFIG`, read before the store it falls back to.
    env: Option<Vec<(String, AuthConfig)>>,
}

/// The credentials for a registry host, as `GetAuthConfig` finds them.
pub fn get(cli: &mut Cli, registry: &str) -> Result<AuthConfig, String> {
    let key = auth_config_key(registry);
    let mut doc = ConfigDoc::load_for(cli);
    let store = store_for(cli, &doc, &key);
    store.get(cli, &mut doc, &key)
}

/// Stores credentials for `auth.server_address` (`GetCredentialsStore`
/// of that address, then `Store`).
pub fn store(cli: &mut Cli, auth: &AuthConfig) -> Result<(), String> {
    let mut doc = ConfigDoc::load_for(cli);
    let store = store_for(cli, &doc, &auth.server_address);
    store.store(cli, &mut doc, auth)
}

/// Erases the credentials stored under `key`.
pub fn erase(cli: &mut Cli, key: &str) -> Result<(), String> {
    let mut doc = ConfigDoc::load_for(cli);
    let store = store_for(cli, &doc, key);
    store.erase(cli, &mut doc, key)
}

/// `RetrieveAuthTokenFromImage`: the `X-Registry-Auth` value for an
/// image's registry, or the helper's error.
pub fn header_for_domain(cli: &mut Cli, domain: &str) -> Result<String, Failure> {
    let auth = get(cli, domain).map_err(Failure::general)?;
    let sent = AuthConfig { username: auth.username, password: auth.password, server_address: auth.server_address, auth: auth.auth, identity_token: auth.identity_token, registry_token: auth.registry_token };
    Ok(sent.header())
}

/// `getAuthConfigKey`.
pub fn auth_config_key(domain: &str) -> String {
    if domain == "docker.io" || domain == "index.docker.io" { INDEX_SERVER.to_owned() } else { domain.to_owned() }
}

fn store_for(cli: &mut Cli, doc: &ConfigDoc, registry: &str) -> Store {
    let key = auth_config_key(registry);
    let helper = doc.cred_helper(&key).filter(|_| !key.is_empty()).or_else(|| doc.text("credsStore")).filter(|h| !h.is_empty());
    let env = match cli.env.get("DOCKER_AUTH_CONFIG").map(str::to_owned) {
        None => None,
        Some(text) => match parse_env_config(&text) {
            Ok(list) => Some(list),
            Err(e) => {
                let _ = cli.err(&format!("Failed to create credential store from DOCKER_AUTH_CONFIG:  {e}\n"));
                None
            }
        },
    };
    Store { helper, env }
}

impl Store {
    fn get(&self, cli: &mut Cli, doc: &mut ConfigDoc, key: &str) -> Result<AuthConfig, String> {
        if let Some(env) = &self.env
            && let Some((_, auth)) = env.iter().find(|(k, _)| k == key)
        {
            return Ok(auth.clone());
        }
        let file = file_get(doc, key);
        let Some(helper) = &self.helper else { return Ok(file) };
        let found = helper_get(cli, helper, key)?;
        let mut auth = file;
        match found {
            None => {
                auth.username.clear();
                auth.password.clear();
                auth.identity_token.clear();
                auth.server_address.clear();
            }
            Some((username, secret)) => {
                if username == "<token>" {
                    auth.username.clear();
                    auth.password.clear();
                    auth.identity_token = secret;
                } else {
                    auth.username = username;
                    auth.password = secret;
                    auth.identity_token.clear();
                }
                auth.server_address = key.to_owned();
            }
        }
        Ok(auth)
    }

    fn store(&self, cli: &mut Cli, doc: &mut ConfigDoc, auth: &AuthConfig) -> Result<(), String> {
        match &self.helper {
            None => file_store(cli, doc, auth),
            Some(helper) => {
                let (username, secret) = if auth.identity_token.is_empty() { (auth.username.as_str(), auth.password.as_str()) } else { ("<token>", auth.identity_token.as_str()) };
                let mut input = String::from("{\"ServerURL\":");
                super::value::json_string(&mut input, &auth.server_address, true);
                input.push_str(",\"Username\":");
                super::value::json_string(&mut input, username, true);
                input.push_str(",\"Secret\":");
                super::value::json_string(&mut input, secret, true);
                input.push_str("}\n");
                run_helper(helper, "store", input.as_bytes()).map_err(|e| format!("error storing credentials - err: {}, out: `{}`", e.err, e.out))?;
                file_store(cli, doc, &auth.redacted())
            }
        }
    }

    fn erase(&self, cli: &mut Cli, doc: &mut ConfigDoc, key: &str) -> Result<(), String> {
        let result = match &self.helper {
            None => file_erase(doc, key),
            Some(helper) => run_helper(helper, "erase", key.as_bytes()).map_err(|e| format!("error erasing credentials - err: {}, out: `{}`", e.err, e.out)).and_then(|_| file_erase(doc, key)),
        };
        match (&self.env, result) {
            (Some(_), Err(e)) => {
                let _ = cli.err(&format!("memorystore:  {e}\n"));
                Ok(())
            }
            (_, result) => result,
        }
    }
}

/// The file store's `Get`: the entry, else the first whose key names the
/// same host, else nothing.
fn file_get(doc: &ConfigDoc, key: &str) -> AuthConfig {
    let auths = doc.auths();
    if let Some((_, auth)) = auths.iter().find(|(k, _)| k == key) {
        return auth.clone();
    }
    auths.into_iter().find(|(k, _)| convert_to_hostname(k) == key).map(|(_, a)| a).unwrap_or_default()
}

static UNENCRYPTED_WARNED: AtomicBool = AtomicBool::new(false);

fn file_store(cli: &mut Cli, doc: &mut ConfigDoc, auth: &AuthConfig) -> Result<(), String> {
    let existing = doc.auths().into_iter().find(|(k, _)| *k == auth.server_address).map(|(_, a)| a);
    let stored = AuthConfig { auth: String::new(), ..auth.clone() };
    if existing.as_ref() == Some(&stored) {
        return Ok(());
    }
    let mut entry = Vec::new();
    let encoded = if auth.username.is_empty() && auth.password.is_empty() { String::new() } else { base64::encode(format!("{}:{}", auth.username, auth.password).as_bytes(), Alphabet::Standard) };
    for (key, value) in [("auth", &encoded), ("identitytoken", &auth.identity_token), ("registrytoken", &auth.registry_token)] {
        if !value.is_empty() {
            entry.push((key.to_owned(), Value::str(value.clone())));
        }
    }
    let auths = doc.auths_mut();
    match auths.iter_mut().find(|(k, _)| *k == auth.server_address) {
        Some(slot) => slot.1 = Value::Map(entry),
        None => auths.push((auth.server_address.clone(), Value::Map(entry))),
    }
    doc.save()?;
    if !auth.password.is_empty() && !UNENCRYPTED_WARNED.swap(true, Ordering::Relaxed) {
        let _ = cli.err(&format!("\nWARNING! Your credentials are stored unencrypted in '{}'.\nConfigure a credential helper to remove this warning. See\nhttps://docs.docker.com/go/credential-store/\n\n", doc.path().display()));
    }
    Ok(())
}

fn file_erase(doc: &mut ConfigDoc, key: &str) -> Result<(), String> {
    if !doc.auths().iter().any(|(k, _)| k == key) {
        return Ok(());
    }
    doc.auths_mut().retain(|(k, _)| k != key);
    doc.save()
}

/// `DetectDefaultStore` with no `credsStore`: the platform's helper when
/// its executable is on `PATH`.
fn detect_default_store(cli: &Cli) -> Option<String> {
    let default = if cfg!(target_os = "macos") {
        "osxkeychain"
    } else if look_path(cli, "pass").is_some() {
        "pass"
    } else {
        "secretservice"
    };
    look_path(cli, &format!("docker-credential-{default}")).map(|_| default.to_owned())
}

/// Go's `exec.LookPath` over this invocation's `PATH`: an executable
/// regular file; a relative result is refused, as Go refuses it.
fn look_path(cli: &Cli, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = cli.env.get_os("PATH")?.to_owned();
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() || dir.is_relative() {
            continue;
        }
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

struct HelperError {
    err: String,
    out: String,
}

/// Runs `docker-credential-HELPER ACTION` with `input` on stdin, its
/// stderr inherited, and returns its stdout.
fn run_helper(helper: &str, action: &str, input: &[u8]) -> Result<Vec<u8>, HelperError> {
    let program = format!("docker-credential-{helper}");
    let child = Command::new(&program).arg(action).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(HelperError { err: format!("exec: \"{program}\": executable file not found in $PATH"), out: String::new() }),
        Err(e) => return Err(HelperError { err: format!("fork/exec {program}: {}", super::errno_text(&e)), out: String::new() }),
    };
    if let Some(mut stdin) = child.stdin.take()
        && let Err(e) = stdin.write_all(input)
        && e.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(HelperError { err: format!("write |1: {}", super::errno_text(&e)), out: String::new() });
    }
    let mut out = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_end(&mut out).map_err(|e| HelperError { err: format!("read |0: {}", super::errno_text(&e)), out: String::new() })?;
    }
    let status = child.wait().map_err(|e| HelperError { err: super::errno_text(&e), out: String::new() })?;
    if status.success() {
        return Ok(out);
    }
    let text = String::from_utf8_lossy(&out).trim().to_owned();
    let err = if text == "no credentials server URL" || text == "no credentials username" {
        text.clone()
    } else {
        use std::os::unix::process::ExitStatusExt;
        match (status.code(), status.signal()) {
            (Some(code), _) => format!("exit status {code}"),
            (None, Some(signal)) => format!("signal: {}", signal_name(signal)),
            (None, None) => "exit status -1".to_owned(),
        }
    };
    Err(HelperError { err, out: text })
}

/// `client.Get`: `None` when the helper has no credentials.
fn helper_get(_cli: &mut Cli, helper: &str, key: &str) -> Result<Option<(String, String)>, String> {
    let out = match run_helper(helper, "get", key.as_bytes()) {
        Ok(out) => out,
        Err(e) if e.out == "credentials not found in native keychain" => return Ok(None),
        Err(e) => return Err(format!("error getting credentials - err: {}, out: `{}`", e.err, e.out)),
    };
    let value = super::value::decode_serde(&out)?;
    let text = |name: &str| value.get(name).and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    Ok(Some((text("Username"), text("Secret"))))
}

fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGKILL => "killed".to_owned(),
        libc::SIGTERM => "terminated".to_owned(),
        libc::SIGINT => "interrupt".to_owned(),
        libc::SIGSEGV => "segmentation fault".to_owned(),
        libc::SIGABRT => "abort trap".to_owned(),
        other => format!("signal {other}"),
    }
}

/// `parseEnvConfig`: `{"auths": {HOST: {"auth": BASE64}}}`, nothing else,
/// with names matched as `encoding/json` matches them and every `auths`
/// member added to one map.
fn parse_env_config(text: &str) -> Result<Vec<(String, AuthConfig)>, String> {
    let bytes = text.as_bytes();
    let (value, end) = match super::value::decode_members(bytes) {
        Ok(decoded) => decoded,
        Err(super::value::DecodeError::Eof) => return Ok(Vec::new()),
        Err(e) => return Err(e.text()),
    };
    if bytes[end..].iter().find(|b| !b" \t\r\n".contains(b)).is_some_and(|b| !matches!(b, b']' | b'}')) {
        return Err("DOCKER_AUTH_CONFIG does not support more than one JSON object".to_owned());
    }
    let root = match value {
        Value::Map(root) => root,
        Value::Nil => Vec::new(),
        other => return Err(format!("json: cannot unmarshal {} into Go value of type configfile.configEnv", other.json_kind())),
    };
    let names = |key: &str, name: &str| key == name || super::value::json_name_folds(key, name);
    let mut merged: Vec<(String, String)> = Vec::new();
    for (key, v) in &root {
        if !names(key, "auths") {
            return Err(format!("json: unknown field {}", super::template::go_quote(key)));
        }
        let Value::Map(auths) = v else { continue };
        for (addr, entry) in auths {
            let Value::Map(fields) = entry else { continue };
            let mut auth = String::new();
            for (name, value) in fields {
                if !names(name, "auth") {
                    return Err(format!("json: unknown field {}", super::template::go_quote(name)));
                }
                auth = value.text().to_owned();
            }
            match merged.iter_mut().find(|(a, _)| a == addr) {
                Some(slot) => slot.1 = auth,
                None => merged.push((addr.clone(), auth)),
            }
        }
    }
    let mut out = Vec::new();
    for (addr, auth) in merged {
        if auth.is_empty() {
            return Err(format!("DOCKER_AUTH_CONFIG environment variable is missing key `auth` for {addr}"));
        }
        let (username, password) = decode_auth_checked(&auth)?;
        out.push((addr.clone(), AuthConfig { username, password, server_address: addr, ..AuthConfig::default() }));
    }
    Ok(out)
}

/// `credentials.ConvertToHostname`.
pub fn convert_to_hostname(maybe_url: &str) -> String {
    let Some((_, rest)) = maybe_url.split_once("://") else {
        return maybe_url.split('/').next().unwrap_or("").to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if hostport.is_empty() {
        return maybe_url.split('/').next().unwrap_or("").to_owned();
    }
    let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
        match inner.split_once(']') {
            Some((h, after)) => (h.to_owned(), after.strip_prefix(':').unwrap_or("").to_owned()),
            None => (hostport.to_owned(), String::new()),
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_owned(), p.to_owned()),
            _ => (hostport.to_owned(), String::new()),
        }
    };
    if port.is_empty() {
        host
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// `decodeAuth`: standard base64 of `user:password`; `None` for anything
/// Docker refuses.
pub fn decode_auth(text: &str) -> Option<(String, String)> {
    decode_auth_checked(text).ok()
}

/// `decodeAuth` with Docker's error for an `auth` it refuses.
fn decode_auth_checked(text: &str) -> Result<(String, String), String> {
    let bytes = base64::decode(text).map_err(|e| e.to_string())?;
    let decoded = String::from_utf8_lossy(&bytes);
    match decoded.split_once(':') {
        Some((user, password)) if !user.is_empty() => Ok((user.to_owned(), password.trim_matches('\0').to_owned())),
        _ => Err("invalid auth configuration file".to_owned()),
    }
}

/// The error `LoadFromReader` stops at for an `auths` entry whose `auth`
/// does not decode, which Docker prints as a config-file warning. Docker
/// meets the entries in Go's random map order; this reports the first by
/// key.
pub fn undecodable(config: &[(String, Value)]) -> Option<String> {
    let Some((_, Value::Map(auths))) = config.iter().rev().find(|(k, _)| k == "auths") else { return None };
    let mut by_key: Vec<&(String, Value)> = auths.iter().collect();
    by_key.sort_by(|a, b| a.0.cmp(&b.0));
    by_key.into_iter().filter_map(|(_, entry)| match entry.get("auth") {
        Some(Value::Str(auth)) if !auth.is_empty() => Some(auth),
        _ => None,
    }).find_map(|auth| decode_auth_checked(auth).err())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_encode_as_moby_does() {
        assert_eq!(AuthConfig::default().header(), "e30=");
        let auth = AuthConfig { username: "u".to_owned(), password: "p?>".to_owned(), server_address: "localhost:5055".to_owned(), ..AuthConfig::default() };
        assert_eq!(auth.json(), r#"{"username":"u","password":"p?\u003e","serveraddress":"localhost:5055"}"#, "json.Marshal escapes HTML");
        assert!(!auth.header().contains(['+', '/']));
        assert_eq!(decode_auth("YzR1c2VyOmM0cGFzcw=="), Some(("c4user".to_owned(), "c4pass".to_owned())));
        assert_eq!(decode_auth("OnBhc3M="), None, "an empty user name is refused");
    }

    #[test]
    fn hosts_convert_as_the_credential_store_does() {
        assert_eq!(convert_to_hostname("https://index.docker.io/v1/"), "index.docker.io");
        assert_eq!(convert_to_hostname("http://localhost:5055/v2/"), "localhost:5055");
        assert_eq!(convert_to_hostname("localhost:5055/foo"), "localhost:5055");
        assert_eq!(convert_to_hostname("https://[::1]:5000/x"), "[::1]:5000");
    }

    #[test]
    fn writes_keep_unrelated_configuration() {
        let dir = std::env::temp_dir().join(format!("ctrs-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), "{\"x-custom\": {\"b\": 1, \"a\": [true]}, \"auths\": {\"other\": {\"auth\": \"YTpi\", \"email\": \"e\"}}, \"psFormat\": \"{{.ID}}\"}").unwrap();
        let mut doc = ConfigDoc::load(&dir);
        doc.auths_mut().push(("localhost:5055".to_owned(), Value::Map(vec![("auth".to_owned(), Value::str("eDp5"))])));
        doc.save().unwrap();
        let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert_eq!(text, "{\n\t\"x-custom\": {\n\t\t\"b\": 1,\n\t\t\"a\": [\n\t\t\ttrue\n\t\t]\n\t},\n\t\"auths\": {\n\t\t\"other\": {\n\t\t\t\"auth\": \"YTpi\",\n\t\t\t\"email\": \"e\"\n\t\t},\n\t\t\"localhost:5055\": {\n\t\t\t\"auth\": \"eDp5\"\n\t\t}\n\t},\n\t\"psFormat\": \"{{.ID}}\"\n}");
        file_erase(&mut doc, "localhost:5055").unwrap();
        assert!(!std::fs::read_to_string(dir.join("config.json")).unwrap().contains("localhost:5055"));
        std::fs::write(dir.join("config.json"), "{bad").unwrap();
        assert!(ConfigDoc::load(&dir).save().unwrap_err().contains("does not overwrite"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
