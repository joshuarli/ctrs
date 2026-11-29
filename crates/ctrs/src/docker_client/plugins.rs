//! Docker CLI plugins, hosted as the Docker CLI 29.10.0 hosts them: the same
//! search path and metadata checks (`cli-plugins/manager`), the same
//! arguments, environment and exit status for the plugin, the same
//! cancellation socket (`cli-plugins/socket`), and `build`, `image build`,
//! `builder` and `bake` handed to buildx (`cmd/docker/builder.go`).
//!
//! Compose and buildx find each other through the same configuration, so
//! they run the binaries this module runs. A plugin that runs the client
//! again (`DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND`) gets the `ctrs-client`
//! entrypoint, which is the native client by its own name.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};

use serde_json::Value;

/// The file-name prefix of every plugin executable.
pub const NAME_PREFIX: &str = "docker-";
/// The executable name that enters the native client by itself, wherever it
/// is run from: a link to `ctrs` named this.
pub const ENTRYPOINT: &str = "ctrs-client";

const METADATA_SUBCOMMAND: &str = "docker-cli-plugin-metadata";
const REEXEC_ENV: &str = "DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND";
const SOCKET_ENV: &str = "DOCKER_CLI_PLUGIN_SOCKET";
const RESOURCE_ATTRIBUTES_ENV: &str = "OTEL_RESOURCE_ATTRIBUTES";
const NAME_FORMAT: &str = "^[a-z][a-z0-9]*$";

/// Searched after the configuration's own directories, on every Unix.
const SYSTEM_DIRS: [&str; 4] = ["/usr/local/lib/docker/cli-plugins", "/usr/local/libexec/docker/cli-plugins", "/usr/lib/docker/cli-plugins", "/usr/libexec/docker/cli-plugins"];

/// The Docker CLI's own top-level commands: a plugin with one of these names
/// is invalid, and the command never runs a plugin.
const BUILTIN_COMMANDS: [&str; 56] = [
    "attach", "bake", "build", "builder", "checkpoint", "commit", "config", "container", "context", "cp", "create", "diff", "events", "exec", "export", "history", "image", "images", "import", "info", "inspect", "kill", "load", "login", "logout", "logs", "manifest", "network", "node", "pause", "plugin", "port", "ps", "pull", "push", "rename", "restart", "rm", "rmi", "run", "save", "search", "secret", "service", "stack", "start", "stats", "stop", "swarm", "system", "tag", "top", "unpause", "update", "version", "volume",
];
const BUILTIN_WAIT: &str = "wait";

const BUILDX_MISSING_WARNING: &str = "DEPRECATED: The legacy builder is deprecated and will be removed in a future release.
            Install the buildx component to build images with BuildKit:
            https://docs.docker.com/go/buildx/";
const BUILDKIT_DISABLED_WARNING: &str = "DEPRECATED: The legacy builder is deprecated and will be removed in a future release.
            BuildKit is currently disabled; enable it by removing the DOCKER_BUILDKIT=0
            environment-variable.";
const BUILDX_MISSING_ERROR: &str = "ERROR: BuildKit is enabled but the buildx component is missing or broken.
       Install the buildx component to build images with BuildKit:
       https://docs.docker.com/go/buildx/";
const BAKE_MISSING_ERROR: &str = "ERROR: docker bake requires the buildx component but it is missing or broken.
       Install the buildx component to use bake:
       https://docs.docker.com/go/buildx/";

fn is_builtin(name: &str) -> bool {
    name == BUILTIN_WAIT || BUILTIN_COMMANDS.contains(&name)
}

fn is_valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase()) && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// What plugin hosting reads from the client configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    /// The configuration directory: `--config`, else `DOCKER_CONFIG`, else `~/.docker`.
    pub dir: PathBuf,
    /// `cliPluginsExtraDirs`, searched before `dir/cli-plugins`.
    pub extra_dirs: Vec<PathBuf>,
    /// `aliases`. The Docker CLI allows only `builder`.
    pub aliases: BTreeMap<String, String>,
}

impl Config {
    /// The configuration in `dir/config.json`; none there is an empty one.
    pub fn load(dir: PathBuf) -> io::Result<Config> {
        let path = dir.join("config.json");
        let value = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Object(Default::default()),
            Err(e) => return Err(e),
        };
        Config::from_value(dir, &value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))
    }

    /// The configuration `DOCKER_CONFIG` or `~/.docker` holds, for ctrs's
    /// own commands, which take no `--config`.
    pub fn from_env() -> io::Result<Config> {
        let dir = match std::env::var_os("DOCKER_CONFIG").filter(|d| !d.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?).join(".docker"),
        };
        Config::load(dir)
    }

    /// The plugin settings of a parsed `config.json`. Keys match as the
    /// Docker CLI's JSON decoding matches them: exactly, else ignoring case.
    pub fn from_value(dir: PathBuf, value: &Value) -> Result<Config, String> {
        let Value::Object(top) = value else { return Err("the configuration is not a JSON object".into()) };
        let extra_dirs = match field(top, "cliPluginsExtraDirs") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(dirs)) => dirs.iter().map(|d| d.as_str().map(PathBuf::from).ok_or("cliPluginsExtraDirs holds a value that is not a path")).collect::<Result<_, _>>()?,
            Some(_) => return Err("cliPluginsExtraDirs is not a list of paths".into()),
        };
        let aliases = match field(top, "aliases") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Object(m)) => m.iter().map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())).ok_or("aliases holds a value that is not a command")).collect::<Result<_, _>>()?,
            Some(_) => return Err("aliases is not an object".into()),
        };
        Ok(Config { dir, extra_dirs, aliases })
    }

    /// Where plugins are looked for, first to last: `cliPluginsExtraDirs`,
    /// the configuration's `cli-plugins`, then the system directories.
    pub fn plugin_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = self.extra_dirs.clone();
        dirs.push(self.dir.join("cli-plugins"));
        dirs.extend(SYSTEM_DIRS.iter().map(PathBuf::from));
        dirs
    }
}

fn field<'a>(object: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a Value> {
    object.get(name).or_else(|| object.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
}

/// What a plugin says about itself (`docker-cli-plugin-metadata`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub schema_version: String,
    pub vendor: String,
    pub version: String,
    pub short_description: String,
    pub url: String,
    pub hidden: bool,
}

/// One candidate plugin, valid or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub name: String,
    pub path: PathBuf,
    pub metadata: Metadata,
    /// Why this candidate is not a usable plugin, in the Docker CLI's words.
    pub error: Option<String>,
    /// Candidates of the same name later in the search path.
    pub shadowed: Vec<PathBuf>,
}

/// Whether a candidate named after a builtin command is invalid: true where
/// the Docker CLI checks against its command tree, false where a plugin
/// (Compose) looks up a sibling with an empty one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtins {
    Conflict,
    Ignore,
}

/// Every plugin name with its candidate paths, highest priority first. A
/// broken link is left out unless `debug` (`-D`) asks to see it.
fn candidates(dirs: &[PathBuf], debug: bool) -> BTreeMap<String, Vec<PathBuf>> {
    let mut found: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                if !debug && std::fs::metadata(entry.path()).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                    continue;
                }
            } else if !kind.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().and_then(|n| n.strip_prefix(NAME_PREFIX)).map(str::to_owned) else { continue };
            found.entry(name).or_default().push(dir.join(entry.file_name()));
        }
    }
    found
}

/// A candidate checked as the Docker CLI checks one: its name, its
/// metadata, which it is run to print, and the metadata's schema and vendor.
fn validate(path: &Path, builtins: Builtins) -> Plugin {
    let name = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(NAME_PREFIX)).unwrap_or_default().to_owned();
    let mut plugin = Plugin { name, path: path.to_owned(), metadata: Metadata::default(), error: None, shadowed: Vec::new() };
    if !is_valid_name(&plugin.name) {
        plugin.error = Some(format!("plugin candidate {:?} did not match {NAME_FORMAT:?}", plugin.name));
        return plugin;
    }
    if builtins == Builtins::Conflict && is_builtin(&plugin.name) {
        plugin.error = Some(format!("plugin {:?} duplicates builtin command", plugin.name));
        return plugin;
    }
    let raw = match fetch_metadata(path) {
        Ok(raw) => raw,
        Err(e) => {
            plugin.error = Some(format!("failed to fetch metadata: {e}"));
            return plugin;
        }
    };
    match parse_metadata(&raw) {
        Ok(m) => plugin.metadata = m,
        Err(e) => {
            plugin.error = Some(format!("invalid metadata: {e}"));
            return plugin;
        }
    }
    if let Err(e) = check_schema_version(&plugin.metadata.schema_version) {
        plugin.error = Some(e);
    } else if plugin.metadata.vendor.is_empty() {
        plugin.error = Some("plugin metadata does not define a vendor".into());
    }
    plugin
}

/// The plugin's metadata output; failures read as Go's process errors do.
fn fetch_metadata(path: &Path) -> Result<Vec<u8>, String> {
    let out = Command::new(path).arg(METADATA_SUBCOMMAND).stdin(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| format!("fork/exec {}: {}", path.display(), errno_text(&e)))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(exit_text(out.status))
    }
}

/// An OS error as Go prints one: "permission denied", not "Permission denied (os error 13)".
fn errno_text(e: &io::Error) -> String {
    let text = e.to_string();
    let text = text.rsplit_once(" (os error ").map_or(text.as_str(), |(t, _)| t);
    let mut chars = text.chars();
    chars.next().map(|c| c.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

fn exit_text(status: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(libc::SIGKILL)) => "signal: killed".into(),
        (None, Some(libc::SIGTERM)) => "signal: terminated".into(),
        (None, Some(libc::SIGINT)) => "signal: interrupt".into(),
        (None, Some(sig)) => format!("signal: {sig}"),
        (None, None) => "exit status unknown".into(),
    }
}

fn parse_metadata(raw: &[u8]) -> Result<Metadata, String> {
    let value: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let Value::Object(o) = &value else { return Err(format!("json: cannot unmarshal {} into Go value of type metadata.Metadata", json_kind(&value))) };
    let text = |name: &str| match field(o, name) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) => Err(format!("json: cannot unmarshal {} into Go struct field Metadata.{name} of type string", json_kind(v))),
    };
    let hidden = match field(o, "Hidden") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(v) => return Err(format!("json: cannot unmarshal {} into Go struct field Metadata.Hidden of type bool", json_kind(v))),
    };
    Ok(Metadata { schema_version: text("SchemaVersion")?, vendor: text("Vendor")?, version: text("Version")?, short_description: text("ShortDescription")?, url: text("URL")?, hidden })
}

fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Schema 0.1.0, or any other version below 2.0.0.
fn check_schema_version(version: &str) -> Result<(), String> {
    if version == "0.1.0" {
        return Ok(());
    }
    if version.is_empty() {
        return Err("plugin SchemaVersion version cannot be empty".into());
    }
    match version.split_once('.').map(|(major, _)| major.parse::<i64>()) {
        Some(Ok(major)) if major > 1 => Err(format!("plugin SchemaVersion {version:?} is not supported: must be lower than 2.0.0")),
        Some(Ok(_)) => Ok(()),
        _ => Err(format!("plugin SchemaVersion {version:?} has wrong format: must be <major>.<minor>.<patch>")),
    }
}

/// Every plugin candidate, sorted by name, each checked (`docker info`'s
/// plugin list).
pub fn list(config: &Config, debug: bool) -> Vec<Plugin> {
    let found = candidates(&config.plugin_dirs(), debug);
    let mut plugins: Vec<Plugin> = std::thread::scope(|s| {
        let checks: Vec<_> = found
            .values()
            .map(|paths| {
                s.spawn(move || {
                    let mut p = validate(&paths[0], Builtins::Conflict);
                    p.shadowed = paths[1..].to_vec();
                    p
                })
            })
            .collect();
        checks.into_iter().map(|c| c.join().expect("a plugin check panicked")).collect()
    });
    plugins.sort_by(|a, b| natural_order(&a.name, &b.name));
    plugins
}

/// The plugin a name refers to, valid or not, as Compose and the builder
/// check look one up; `None` when there is no candidate at all.
pub fn get(config: &Config, name: &str, builtins: Builtins) -> Option<Plugin> {
    let mut found = candidates(&config.plugin_dirs(), false);
    let paths = found.remove(name)?;
    let mut p = validate(&paths[0], builtins);
    p.shadowed = paths[1..].to_vec();
    Some(p)
}

/// The plugin a command runs: the first file of that name on the search
/// path, if it is valid. An invalid one is not run and hides those after it.
pub fn find(config: &Config, name: &str) -> Option<Plugin> {
    if !is_valid_name(name) {
        return None;
    }
    let exe = format!("{NAME_PREFIX}{name}");
    for dir in config.plugin_dirs() {
        let path = dir.join(&exe);
        if std::fs::metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            continue;
        }
        let plugin = validate(&path, Builtins::Conflict);
        return plugin.error.is_none().then_some(plugin);
    }
    None
}

/// Runs of digits compare by value, everything else byte by byte.
fn natural_order(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (si, sj) = (i, j);
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let (x, y) = (trim_zeros(&a[si..i]), trim_zeros(&b[sj..j]));
            match x.len().cmp(&y.len()).then_with(|| x.cmp(y)) {
                Ordering::Equal => {}
                o => return o,
            }
        } else {
            match a[i].cmp(&b[j]) {
                Ordering::Equal => {}
                o => return o,
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&d| d == b'0').count();
    &digits[zeros.min(digits.len().saturating_sub(1))..]
}

/// One client command line, as the plugin host needs it.
pub struct Invocation<'a> {
    /// Everything after `ctrs client`, or after the entrypoint's own name.
    pub args: &'a [String],
    /// Where the command starts in `args`, after the global options.
    pub command: usize,
    pub config: &'a Config,
    /// The current context's name, as `docker context show` prints it.
    pub context: &'a str,
    /// The engine socket the global options and environment select.
    pub endpoint: &'a Path,
    /// `DOCKER_HOST` for plugins when nothing selected an endpoint and the
    /// client chose ctrs's socket by default; `None` leaves the user's
    /// options, variables and contexts to select it for the plugin too.
    pub default_host: Option<&'a str>,
}

/// What [`dispatch`] did with a command line.
#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// It ran a plugin or `system dial-stdio`; exit with this status.
    Exit(u8),
    /// Not a plugin's: a builtin command, or no plugin of that name.
    NotPlugin,
}

/// Runs a command line's plugin, if it has one. Before any command, as
/// the Docker CLI does, checks `aliases` and `DOCKER_BUILDKIT` and hands
/// `build`, `image build`, `builder` and `bake` to the builder plugin.
/// An `Err` is the message to print as is, and exit 1.
pub fn dispatch(inv: &Invocation) -> io::Result<Dispatch> {
    check_aliases(&inv.config.aliases)?;
    let buildkit = buildkit_env()?;
    let command = &inv.args[inv.command..];
    if command == ["system", "dial-stdio"] {
        dial_stdio(inv.endpoint)?;
        return Ok(Dispatch::Exit(0));
    }
    let (args, env, command_path) = match forward_to_builder(inv, buildkit)? {
        Some(f) => f,
        None => {
            let Some(name) = command.first() else { return Ok(Dispatch::NotPlugin) };
            if is_builtin(name) {
                return Ok(Dispatch::NotPlugin);
            }
            (inv.args.to_vec(), Vec::new(), format!("docker {name}"))
        }
    };
    let Some(plugin) = find(inv.config, &args[inv.command]) else { return Ok(Dispatch::NotPlugin) };
    let mut env = env;
    if let Some(host) = inv.default_host {
        env.push(("DOCKER_HOST".into(), host.to_owned()));
    }
    run(&plugin, &args, &env, &command_path).map(Dispatch::Exit)
}

/// Only `builder` may be aliased, and not to a builtin command.
fn check_aliases(aliases: &BTreeMap<String, String>) -> io::Result<()> {
    for (key, target) in aliases {
        if key != "builder" {
            return Err(io::Error::other(format!("not allowed to alias {key:?} (allowed: map[string]struct {{}}{{\"builder\":struct {{}}{{}}}})")));
        }
        if target.split(' ').next().is_some_and(is_builtin) {
            return Err(io::Error::other(format!("not allowed to alias with builtin {target:?} as target")));
        }
    }
    Ok(())
}

/// `DOCKER_BUILDKIT`, read as Go's `strconv.ParseBool` reads it.
fn buildkit_env() -> io::Result<Option<bool>> {
    match std::env::var("DOCKER_BUILDKIT") {
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) => parse_bool(&v)
            .map(Some)
            .ok_or_else(|| io::Error::other(format!("DOCKER_BUILDKIT environment variable expects boolean value: strconv.ParseBool: parsing {v:?}: invalid syntax"))),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(io::Error::other("DOCKER_BUILDKIT environment variable expects boolean value")),
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

type Forwarded = (Vec<String>, Vec<(String, String)>, String);

/// A build command handed to the builder plugin: its arguments, the
/// environment it adds and the command path its telemetry names. `None`
/// leaves the command to the builtin (legacy) builder.
fn forward_to_builder(inv: &Invocation, buildkit: Option<bool>) -> io::Result<Option<Forwarded>> {
    let command = &inv.args[inv.command..];
    let mut disabled = buildkit == Some(false);
    let mut use_builder = buildkit == Some(true);
    if disabled && command.first().is_some_and(|c| c == "bake") {
        disabled = false;
    }
    let alias = inv.config.aliases.get("builder");
    let use_alias = alias.is_some();
    use_builder |= use_alias;
    let alias = alias.map_or("buildx", String::as_str);
    let Some((replacement, command_path)) = builder_command(command, alias) else { return Ok(None) };
    if disabled {
        eprint!("{BUILDKIT_DISABLED_WARNING}\n\n");
        return Ok(None);
    }
    let problem = match get(inv.config, alias, Builtins::Conflict) {
        None => Some(None),
        Some(p) => p.error.map(Some),
    };
    if let Some(problem) = problem {
        let with_cause = |msg: &str| match &problem {
            Some(cause) => format!("{cause}\n\n{msg}"),
            None => msg.to_owned(),
        };
        if command.first().is_some_and(|c| c == "bake") {
            return Err(io::Error::other(with_cause(BAKE_MISSING_ERROR)));
        }
        if use_builder {
            return Err(io::Error::other(with_cause(BUILDX_MISSING_ERROR)));
        }
        eprint!("{}\n\n", with_cause(BUILDX_MISSING_WARNING));
        return Ok(None);
    }
    let mut env = Vec::new();
    if !use_alias && !names_builder(command, std::env::var("BUILDX_BUILDER").ok().as_deref()) {
        env.push(("BUILDX_BUILDER".to_owned(), inv.context.to_owned()));
    }
    let mut args = inv.args[..inv.command].to_vec();
    args.extend(replacement);
    Ok(Some((args, env, command_path.to_owned())))
}

/// The command a build command becomes, and the command path the Docker
/// CLI records for it.
fn builder_command(command: &[String], alias: &str) -> Option<(Vec<String>, &'static str)> {
    let at = |words: &[&str]| command.len() >= words.len() && command.iter().zip(words).all(|(c, w)| c == w);
    let (consumed, mut replacement, path) = if at(&["bake"]) {
        (1, vec![alias.to_owned(), "bake".to_owned()], "docker")
    } else if at(&["builder"]) {
        (1, vec![alias.to_owned()], "docker builder")
    } else if at(&["build"]) {
        (1, vec![alias.to_owned(), "build".to_owned()], "docker")
    } else if at(&["image", "build"]) {
        (2, vec![alias.to_owned(), "build".to_owned()], "docker image")
    } else {
        return None;
    };
    replacement.extend(command[consumed..].iter().cloned());
    Some((replacement, path))
}

/// Whether the command names a builder itself (`--builder`) or
/// `BUILDX_BUILDER` does. Reads `--builder` as the Docker CLI's flag set does,
/// which stops at the first flag it doesn't know.
fn names_builder(command: &[String], env: Option<&str>) -> bool {
    let mut words = command.iter();
    while let Some(w) = words.next() {
        if w == "--" {
            break;
        }
        if let Some(flag) = w.strip_prefix("--") {
            let (name, value) = flag.split_once('=').map_or((flag, None), |(n, v)| (n, Some(v.to_owned())));
            if name != "builder" {
                break;
            }
            match value.or_else(|| words.next().cloned()) {
                Some(v) if !v.is_empty() => return true,
                Some(_) => continue,
                None => break,
            }
        } else if w.len() > 1 && w.starts_with('-') {
            break;
        }
    }
    env.is_some_and(|v| !v.is_empty())
}

/// `system dial-stdio`: the engine connection on stdin and stdout, for a
/// plugin that reaches the engine through the client (and over SSH). Ends
/// when the engine closes; stdin's end only closes the sending half.
pub fn dial_stdio(socket: &Path) -> io::Result<()> {
    let conn = UnixStream::connect(socket).map_err(|e| io::Error::new(e.kind(), format!("failed to open the raw stream connection: dial unix {}: connect: {}", socket.display(), errno_text(&e))))?;
    let (stop, stopped) = UnixStream::pair()?;
    std::thread::scope(|s| {
        let upload = s.spawn(|| copy_stdin(&conn, &stopped));
        let download = copy_flushed(&conn, &mut io::stdout().lock()).map_err(|e| io::Error::new(e.kind(), format!("error while Copy (stream to stdout): {e}")));
        let _ = conn.shutdown(Shutdown::Read);
        drop(stop);
        let upload = upload.join().unwrap_or_else(|_| Err(io::Error::other("the stdin copy panicked")));
        upload.and(download)
    })
}

/// Stdin to the engine until stdin ends, then closes the sending half;
/// returns early once `stop` is closed.
fn copy_stdin(conn: &UnixStream, stop: &UnixStream) -> io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        let mut fds = [libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // SAFETY: poll on two pollfd entries owned by this frame.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents != 0 {
            return Ok(());
        }
        let n = match io::stdin().lock().read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = conn.shutdown(Shutdown::Both);
                return Err(io::Error::new(e.kind(), format!("error while Copy (stdin to stream): {e}")));
            }
        };
        if n == 0 {
            return conn.shutdown(Shutdown::Write);
        }
        if let Err(e) = (&mut &*conn).write_all(&buf[..n]) {
            let _ = conn.shutdown(Shutdown::Both);
            return Err(io::Error::new(e.kind(), format!("error while Copy (stdin to stream): {e}")));
        }
    }
}

/// Copies to `out` as bytes arrive, flushing each piece through stdout's
/// line buffer.
fn copy_flushed(mut from: &UnixStream, out: &mut impl Write) -> io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return out.flush(),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        out.write_all(&buf[..n])?;
        out.flush()?;
    }
}

/// The executable a plugin runs to reach this client again: the
/// `ctrs-client` entrypoint, by an absolute path that works from another
/// terminal. Either the one this process was started as, or the link beside
/// the `ctrs` executable. Each must be this very executable.
pub fn reentry_executable() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let me = std::fs::metadata(&exe)?;
    let same = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.dev() == me.dev() && m.ino() == me.ino());
    let started_as = std::env::args_os().next().map(PathBuf::from).filter(|a| a.file_name().is_some_and(|n| n == ENTRYPOINT));
    if let Some(path) = started_as.and_then(|a| absolute_command(&a)).filter(|p| same(p)) {
        return Ok(path);
    }
    let beside = exe.with_file_name(ENTRYPOINT);
    match std::fs::symlink_metadata(&beside) {
        Ok(_) if same(&beside) => Ok(beside),
        Ok(_) => Err(io::Error::other(format!("{} is not a link to {}, so plugins cannot run this client again; replace it with `ln -sf {} {}`", beside.display(), exe.display(), ENTRY_TARGET, beside.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(io::Error::other(format!("plugins run this client again through {}, which is missing; make it with `ln -s {} {}`", beside.display(), ENTRY_TARGET, beside.display())))
        }
        Err(e) => Err(e),
    }
}

const ENTRY_TARGET: &str = "ctrs";

/// A command name as a shell would find it: a path relative to the working
/// directory, or the first executable of that name on `PATH`.
fn absolute_command(name: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let cwd = std::env::current_dir().ok()?;
    if name.components().count() > 1 {
        return Some(cwd.join(name));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| cwd.join(d).join(name))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Termination signals and child exits, as bytes on a socket pair: a
/// signal handler may only write.
static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note_signal(sig: libc::c_int) {
    let fd = SIGNAL_FD.load(AtomicOrdering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = sig as u8;
    let errno = errno_location();
    // SAFETY: errno_location points at this thread's errno, valid for the thread's life.
    let saved = unsafe { errno.read() };
    // SAFETY: write(2) is async-signal-safe; the descriptor stays open while the handler is installed.
    unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    // SAFETY: as for the read above.
    unsafe { errno.write(saved) };
}

#[cfg(target_os = "macos")]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: __error takes no arguments and returns this thread's errno; async-signal-safe.
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: __errno_location takes no arguments and returns this thread's errno; async-signal-safe.
    unsafe { libc::__errno_location() }
}

const NOTED_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGCHLD];

/// The handlers for [`NOTED_SIGNALS`] while a plugin runs; dropping puts
/// back what was there.
struct SignalNotes {
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

impl std::fmt::Debug for SignalNotes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalNotes").field("signals", &self.previous.iter().map(|(s, _)| s).collect::<Vec<_>>()).finish()
    }
}

impl SignalNotes {
    /// Fails, putting back whatever it changed, if any handler cannot be installed.
    fn install(fd: libc::c_int) -> io::Result<SignalNotes> {
        SIGNAL_FD.store(fd, AtomicOrdering::Relaxed);
        let mut notes = SignalNotes { previous: Vec::new() };
        for sig in NOTED_SIGNALS {
            // SAFETY: sigaction is a plain C struct; all zeroes is a valid value.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            // SAFETY: sigemptyset initializes the mask it is handed.
            unsafe { libc::sigemptyset(&mut action.sa_mask) };
            // SAFETY: as above.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: both pointers are to live sigaction values; the handler only writes a byte.
            if unsafe { libc::sigaction(sig, &action, &mut old) } != 0 {
                return Err(io::Error::last_os_error());
            }
            notes.previous.push((sig, old));
        }
        Ok(notes)
    }
}

impl Drop for SignalNotes {
    fn drop(&mut self) {
        for (sig, old) in &self.previous {
            // SAFETY: restores the action sigaction returned for this signal.
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
        SIGNAL_FD.store(-1, AtomicOrdering::Relaxed);
    }
}

/// The socket whose closing tells a plugin to cancel
/// (`DOCKER_CLI_PLUGIN_SOCKET`). Abstract on Linux. On macOS a path must fit
/// in 104 bytes, so a `TMPDIR` too long for one gives way to the per-user
/// temporary directory, which always fits; the Docker CLI runs the plugin
/// without a socket then, and an interrupted plugin never learns of it.
#[derive(Debug)]
struct CancelSocket {
    listener: Option<UnixListener>,
    connections: Vec<UnixStream>,
    path: Option<PathBuf>,
    address: String,
}

/// sockaddr_un's sun_path, NUL included.
#[cfg(not(target_os = "linux"))]
const SOCKET_PATH_MAX: usize = 104;

impl CancelSocket {
    fn open() -> io::Result<CancelSocket> {
        let name = format!("docker_cli_{}", random_hex()?);
        Self::bind(&name)
    }

    #[cfg(target_os = "linux")]
    fn bind(name: &str) -> io::Result<CancelSocket> {
        use std::os::linux::net::SocketAddrExt;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
        let listener = UnixListener::bind_addr(&addr).map_err(|e| io::Error::new(e.kind(), format!("plugin cancellation socket @{name}: {e}")))?;
        listener.set_nonblocking(true)?;
        Ok(CancelSocket { listener: Some(listener), connections: Vec::new(), path: None, address: format!("@{name}") })
    }

    #[cfg(not(target_os = "linux"))]
    fn bind(name: &str) -> io::Result<CancelSocket> {
        let mut failures = Vec::new();
        for dir in socket_dirs() {
            let path = dir.join(name);
            if path.as_os_str().len() >= SOCKET_PATH_MAX {
                failures.push(format!("{}: longer than {} bytes", path.display(), SOCKET_PATH_MAX - 1));
                continue;
            }
            match UnixListener::bind(&path) {
                Ok(listener) => {
                    listener.set_nonblocking(true)?;
                    let address = path.to_string_lossy().into_owned();
                    return Ok(CancelSocket { listener: Some(listener), connections: Vec::new(), path: Some(path), address });
                }
                Err(e) => failures.push(format!("{}: {e}", path.display())),
            }
        }
        Err(io::Error::other(format!("no plugin cancellation socket: {}", failures.join("; "))))
    }

    /// Takes every connection waiting to be accepted.
    fn accept(&mut self) {
        let Some(listener) = &self.listener else { return };
        while let Ok((conn, _)) = listener.accept() {
            self.connections.push(conn);
        }
    }

    /// Ends every connection, which the plugins read as an end of file,
    /// and takes no more.
    fn close(&mut self) {
        for conn in self.connections.drain(..) {
            let _ = conn.shutdown(Shutdown::Both);
        }
        if self.listener.take().is_some()
            && let Some(path) = &self.path
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for CancelSocket {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(not(target_os = "linux"))]
fn socket_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![std::env::temp_dir()];
    dirs.extend(user_temp_dir());
    dirs
}

#[cfg(target_os = "macos")]
fn user_temp_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; 1024];
    // SAFETY: confstr writes at most buf.len() bytes, its NUL included, and
    // returns the length it needs.
    let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    if n == 0 || n > buf.len() {
        return None;
    }
    buf.truncate(n - 1);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

#[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
fn user_temp_dir() -> Option<PathBuf> {
    None
}

fn random_hex() -> io::Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// `OTEL_RESOURCE_ATTRIBUTES` with the command path added, as W3C baggage.
fn resource_attributes(command_path: &str) -> String {
    let mut value = String::new();
    for b in command_path.bytes() {
        if matches!(b, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E) && b != b'%' {
            value.push(b as char);
        } else {
            value.push_str(&format!("%{b:02X}"));
        }
    }
    let ours = format!("docker.cli.cobra.command_path={value}");
    match std::env::var(RESOURCE_ATTRIBUTES_ENV).map(|v| v.trim().to_owned()) {
        Ok(theirs) if !theirs.is_empty() => format!("{theirs},{ours}"),
        _ => ours,
    }
}

/// Runs a plugin as the Docker CLI does and returns the status to exit
/// with. The plugin gets the client's arguments, standard streams, working
/// directory and environment, plus the reentry executable, the
/// cancellation socket and `env`.
///
/// A SIGINT or SIGTERM closes the socket, unless stdout is a terminal,
/// whose signals reach the plugin from the kernel; a third one kills the
/// plugin. The plugin's exit status is the client's, 255 if a signal ended
/// it, and 1 if the client killed it.
pub fn run(plugin: &Plugin, args: &[String], env: &[(String, String)], command_path: &str) -> io::Result<u8> {
    let reentry = reentry_executable()?;
    let (signals, signal_writer) = UnixStream::pair()?;
    signals.set_nonblocking(true)?;
    signal_writer.set_nonblocking(true)?;
    let _notes = SignalNotes::install(signal_writer.as_raw_fd())?;
    let mut socket = CancelSocket::open()?;
    let mut cmd = Command::new(&plugin.path);
    cmd.args(args).env(REEXEC_ENV, &reentry).env(RESOURCE_ATTRIBUTES_ENV, resource_attributes(command_path)).env(SOCKET_ENV, &socket.address).envs(env.iter().map(|(k, v)| (k, v)));
    let mut child = cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("fork/exec {}: {}", plugin.path.display(), errno_text(&e))))?;
    let mut watch = Watch { terminal: io::stdout().is_terminal(), terminations: 0, killed: false };
    let status = match watch.until_exit(&mut child, &signals, &mut socket) {
        Ok(status) => status,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    socket.close();
    if watch.killed && !status.success() {
        eprintln!("got 3 SIGTERM/SIGINTs, forcefully exiting");
        return Ok(1);
    }
    Ok(status.code().map_or(255, |c| c as u8))
}

/// The client's side of a running plugin: which termination signals came
/// and whether it had to kill the plugin.
#[derive(Debug)]
struct Watch {
    terminal: bool,
    terminations: u32,
    killed: bool,
}

impl Watch {
    fn until_exit(&mut self, child: &mut std::process::Child, signals: &UnixStream, socket: &mut CancelSocket) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            let listener = socket.listener.as_ref().map_or(-1, |l| l.as_raw_fd());
            let mut fds = [libc::pollfd { fd: signals.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: listener, events: libc::POLLIN, revents: 0 }];
            // SAFETY: poll on two pollfd entries owned by this frame; a negative fd is skipped.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            socket.accept();
            let mut noted = [0u8; 16];
            while let Ok(n @ 1..) = (&mut &*signals).read(&mut noted) {
                for &sig in &noted[..n] {
                    if sig as libc::c_int != libc::SIGCHLD {
                        self.terminated(child, socket);
                    }
                }
            }
        }
    }

    /// A SIGINT or SIGTERM. A terminal's reach the plugin from the kernel,
    /// so they are left to it.
    fn terminated(&mut self, child: &mut std::process::Child, socket: &mut CancelSocket) {
        if self.terminal {
            return;
        }
        self.terminations += 1;
        socket.close();
        if self.terminations >= 3 && !self.killed {
            self.killed = true;
            let _ = child.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ctrs-plugins-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn plugin(dir: &Path, name: &str, metadata: &str) -> PathBuf {
        let path = dir.join(format!("docker-{name}"));
        let script = format!("#!/bin/sh\nif [ \"$1\" = docker-cli-plugin-metadata ]; then printf '%s' '{metadata}'; exit 0; fi\nexit 0\n");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    const GOOD: &str = r#"{"SchemaVersion":"0.1.0","Vendor":"t"}"#;

    fn config(d: &Path) -> Config {
        Config { dir: d.join("cfg"), extra_dirs: vec![d.join("extra")], aliases: BTreeMap::new() }
    }

    #[test]
    fn extra_dirs_come_first_and_shadow_the_config_dir() {
        let d = scratch("order");
        let cfg = config(&d);
        let ours = plugin(&d.join("extra"), "probe", r#"{"SchemaVersion":"0.1.0","Vendor":"extra"}"#);
        let theirs = plugin(&d.join("cfg/cli-plugins"), "probe", r#"{"SchemaVersion":"0.1.0","Vendor":"cfg"}"#);
        let found = find(&cfg, "probe").unwrap();
        assert_eq!((found.path.as_path(), found.metadata.vendor.as_str()), (ours.as_path(), "extra"));
        let listed = list(&cfg, false);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].shadowed, vec![theirs.clone()]);
        assert_eq!(get(&cfg, "probe", Builtins::Conflict).unwrap().shadowed, vec![theirs]);
        assert_eq!(cfg.plugin_dirs()[..2], [d.join("extra"), d.join("cfg/cli-plugins")]);
        assert_eq!(cfg.plugin_dirs()[2..], SYSTEM_DIRS.map(PathBuf::from));
    }

    #[test]
    fn an_invalid_plugin_is_never_run_and_hides_a_valid_one_after_it() {
        let d = scratch("hide");
        let cfg = config(&d);
        plugin(&d.join("extra"), "probe", r#"{"SchemaVersion":"0.1.0"}"#);
        plugin(&d.join("cfg/cli-plugins"), "probe", GOOD);
        assert_eq!(find(&cfg, "probe"), None);
        assert_eq!(get(&cfg, "probe", Builtins::Conflict).unwrap().error.as_deref(), Some("plugin metadata does not define a vendor"));
    }

    #[test]
    fn a_broken_link_is_passed_over_for_the_next_candidate() {
        let d = scratch("broken");
        let cfg = config(&d);
        std::fs::create_dir_all(d.join("extra")).unwrap();
        std::os::unix::fs::symlink(d.join("nowhere"), d.join("extra/docker-probe")).unwrap();
        let good = plugin(&d.join("cfg/cli-plugins"), "probe", GOOD);
        assert_eq!(find(&cfg, "probe").unwrap().path, good);
        assert_eq!(list(&cfg, false)[0].shadowed, Vec::<PathBuf>::new());
        assert_eq!(list(&cfg, true)[0].path, d.join("extra/docker-probe"), "debug lists the broken link first");
    }

    #[test]
    fn metadata_is_checked_as_the_docker_cli_checks_it() {
        let d = scratch("meta");
        let cfg = Config { dir: d.clone(), extra_dirs: Vec::new(), aliases: BTreeMap::new() };
        let dir = d.join("cli-plugins");
        let cases: &[(&str, &str, Option<&str>)] = &[
            ("good", GOOD, None),
            ("lower", r#"{"schemaversion":"0.1.0","vendor":"t"}"#, None),
            ("one", r#"{"SchemaVersion":"1.9","Vendor":"t"}"#, None),
            ("novendor", r#"{"SchemaVersion":"0.1.0"}"#, Some("plugin metadata does not define a vendor")),
            ("two", r#"{"SchemaVersion":"2.0.0","Vendor":"t"}"#, Some(r#"plugin SchemaVersion "2.0.0" is not supported: must be lower than 2.0.0"#)),
            ("empty", r#"{"Vendor":"t"}"#, Some("plugin SchemaVersion version cannot be empty")),
            ("words", r#"{"SchemaVersion":"abc","Vendor":"t"}"#, Some(r#"plugin SchemaVersion "abc" has wrong format: must be <major>.<minor>.<patch>"#)),
            ("list", "[]", Some("invalid metadata: json: cannot unmarshal array into Go value of type metadata.Metadata")),
            ("typed", r#"{"SchemaVersion":1,"Vendor":"t"}"#, Some("invalid metadata: json: cannot unmarshal number into Go struct field Metadata.SchemaVersion of type string")),
            ("build", GOOD, Some(r#"plugin "build" duplicates builtin command"#)),
            ("wait", GOOD, Some(r#"plugin "wait" duplicates builtin command"#)),
        ];
        for (name, meta, _) in cases {
            plugin(&dir, name, meta);
        }
        std::fs::write(dir.join("docker-Upper"), "").unwrap();
        std::fs::write(dir.join("docker-noexec"), "").unwrap();
        let failing = dir.join("docker-fails");
        std::fs::write(&failing, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();
        let listed: BTreeMap<_, _> = list(&cfg, false).into_iter().map(|p| (p.name.clone(), p)).collect();
        for (name, _, want) in cases {
            assert_eq!(listed[*name].error.as_deref(), *want, "{name}");
            assert_eq!(find(&cfg, name).is_some(), want.is_none(), "{name} runs only when valid");
        }
        assert_eq!(listed["Upper"].error.as_deref(), Some(r#"plugin candidate "Upper" did not match "^[a-z][a-z0-9]*$""#));
        assert_eq!(listed["noexec"].error.as_deref(), Some(format!("failed to fetch metadata: fork/exec {}: permission denied", dir.join("docker-noexec").display()).as_str()));
        assert_eq!(listed["fails"].error.as_deref(), Some("failed to fetch metadata: exit status 3"));
        assert_eq!(listed["lower"].metadata.vendor, "t");
        assert!(get(&cfg, "build", Builtins::Ignore).unwrap().error.is_none(), "a plugin's own lookup has no builtins");
    }

    #[test]
    fn plugins_sort_with_numbers_in_order() {
        let mut names = vec!["b10", "b9", "a", "b09x", "b"];
        names.sort_by(|a, b| natural_order(a, b));
        assert_eq!(names, ["a", "b", "b9", "b09x", "b10"]);
    }

    #[test]
    fn config_reads_extra_dirs_and_aliases_and_refuses_wrong_types() {
        let v = serde_json::json!({"cliPluginsExtraDirs": ["/a", "/b"], "aliases": {"builder": "buildx"}, "auths": {}});
        let c = Config::from_value(PathBuf::from("/c"), &v).unwrap();
        assert_eq!(c.extra_dirs, [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(c.aliases.get("builder").map(String::as_str), Some("buildx"));
        let lower = Config::from_value(PathBuf::from("/c"), &serde_json::json!({"clipluginsextradirs": ["/x"]})).unwrap();
        assert_eq!(lower.extra_dirs, [PathBuf::from("/x")]);
        assert!(Config::from_value(PathBuf::from("/c"), &serde_json::json!({"cliPluginsExtraDirs": "/a"})).is_err());
        assert!(Config::from_value(PathBuf::from("/c"), &serde_json::json!({"aliases": {"builder": 1}})).is_err());
    }

    #[test]
    fn only_a_builder_alias_to_a_plugin_is_allowed() {
        let alias = |k: &str, v: &str| BTreeMap::from([(k.to_owned(), v.to_owned())]);
        assert!(check_aliases(&alias("builder", "buildx")).is_ok());
        assert_eq!(check_aliases(&alias("foo", "bar")).unwrap_err().to_string(), r#"not allowed to alias "foo" (allowed: map[string]struct {}{"builder":struct {}{}})"#);
        assert_eq!(check_aliases(&alias("builder", "image")).unwrap_err().to_string(), r#"not allowed to alias with builtin "image" as target"#);
    }

    #[test]
    fn build_commands_become_builder_plugin_commands() {
        let v = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(builder_command(&v("build -t x ."), "buildx"), Some((v("buildx build -t x ."), "docker")));
        assert_eq!(builder_command(&v("image build ."), "buildx"), Some((v("buildx build ."), "docker image")));
        assert_eq!(builder_command(&v("builder prune -f"), "buildx"), Some((v("buildx prune -f"), "docker builder")));
        assert_eq!(builder_command(&v("bake"), "mine"), Some((v("mine bake"), "docker")));
        assert_eq!(builder_command(&v("image ls"), "buildx"), None);
        assert_eq!(builder_command(&v("run build"), "buildx"), None);
    }

    #[test]
    fn a_builder_is_named_by_flag_until_an_unknown_flag_or_by_env() {
        let v = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert!(names_builder(&v("build --builder foo ."), None));
        assert!(names_builder(&v("build . --builder=foo"), None));
        assert!(!names_builder(&v("build -t x --builder foo ."), None), "the flag set stops at -t");
        assert!(!names_builder(&v("build . -- --builder foo"), None));
        assert!(!names_builder(&v("build ."), Some("")));
        assert!(names_builder(&v("build ."), Some("bar")));
    }

    #[test]
    fn go_parse_bool_spellings() {
        for t in ["1", "t", "T", "true", "TRUE", "True"] {
            assert_eq!(parse_bool(t), Some(true));
        }
        for f in ["0", "f", "F", "false", "FALSE", "False"] {
            assert_eq!(parse_bool(f), Some(false));
        }
        assert_eq!(parse_bool("yes"), None);
        assert_eq!(parse_bool("tRUE"), None);
    }

    #[test]
    fn resource_attributes_escape_as_baggage() {
        assert!(resource_attributes("docker compose").ends_with("docker.cli.cobra.command_path=docker%20compose"));
        assert!(resource_attributes("a,b;c%").ends_with("=a%2Cb%3Bc%25"));
    }

    #[test]
    fn the_cancellation_socket_ends_its_connections_on_close() {
        let mut socket = CancelSocket::open().unwrap();
        #[cfg(target_os = "linux")]
        let mut conn = {
            use std::os::linux::net::SocketAddrExt;
            assert!(socket.address.starts_with("@docker_cli_"));
            UnixStream::connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(&socket.address.as_bytes()[1..]).unwrap()).unwrap()
        };
        #[cfg(not(target_os = "linux"))]
        let mut conn = UnixStream::connect(&socket.address).unwrap();
        assert_eq!(socket.address.len(), socket.address.rfind("docker_cli_").unwrap() + "docker_cli_".len() + 32);
        let mut fds = [libc::pollfd { fd: socket.listener.as_ref().unwrap().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // SAFETY: poll on one pollfd this test owns.
        unsafe { libc::poll(fds.as_mut_ptr(), 1, 5000) };
        socket.accept();
        assert_eq!(socket.connections.len(), 1);
        socket.close();
        let mut b = [0u8; 1];
        assert_eq!(conn.read(&mut b).unwrap(), 0, "the plugin reads an end of file");
        if let Some(path) = &socket.path {
            assert!(!path.exists(), "the socket file is removed");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_tmpdir_too_long_for_a_socket_gives_way_to_the_user_temp_dir() {
        let long = std::env::temp_dir().join("x".repeat(80));
        let dirs = {
            let mut d = vec![long.clone()];
            d.extend(user_temp_dir());
            d
        };
        assert!(dirs.len() == 2 && dirs[1].join("docker_cli_00000000000000000000000000000000").as_os_str().len() < SOCKET_PATH_MAX, "{dirs:?}");
        assert!(long.join("docker_cli_00000000000000000000000000000000").as_os_str().len() >= SOCKET_PATH_MAX);
    }
}
