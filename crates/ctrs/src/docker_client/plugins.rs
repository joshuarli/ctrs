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

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde_json::Value;

use super::endpoint::Source;
use super::signals;
use super::{Cli, Environment, Failure, errno_text};

/// The file-name prefix of every plugin executable.
pub const NAME_PREFIX: &str = "docker-";
/// The executable name that enters the native client by itself, wherever it
/// is run from: a link to `ctrs` named this.
pub const ENTRYPOINT: &str = "ctrs-client";

const METADATA_SUBCOMMAND: &str = "docker-cli-plugin-metadata";
pub const REEXEC_ENV: &str = "DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND";
const SOCKET_ENV: &str = "DOCKER_CLI_PLUGIN_SOCKET";
const RESOURCE_ATTRIBUTES_ENV: &str = "OTEL_RESOURCE_ATTRIBUTES";
const NAME_FORMAT: &str = "^[a-z][a-z0-9]*$";

/// Searched after the configuration's own directories, on every Unix.
const SYSTEM_DIRS: [&str; 4] = ["/usr/local/lib/docker/cli-plugins", "/usr/local/libexec/docker/cli-plugins", "/usr/lib/docker/cli-plugins", "/usr/libexec/docker/cli-plugins"];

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
/// The plugins `docs/install.md` installs; when one of them is missing, the
/// client adds [`install_note`] to Docker's words.
const INSTALLED_PLUGINS: [&str; 2] = ["buildx", "compose"];

/// The line this client adds where Docker sends a user without buildx or
/// Compose to Docker's documentation: where ctrs's own installation steps
/// are.
pub fn install_note(program: &str) -> String {
    format!("{program}: to install buildx and Compose for ctrs, follow \"Installing the client plugins\" in ctrs's docs/install.md")
}

/// A Docker CLI top-level command: a plugin of that name is invalid, and
/// the command never runs a plugin.
fn is_builtin(name: &str) -> bool {
    super::find(super::COMMANDS, name).is_some()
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
            Ok(b) => super::configfile::decode_serde(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))?,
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

    /// The plugin settings of a `config.json` decoded as Go decodes it
    /// ([`super::configfile::decode_serde`]). A value of the wrong kind
    /// decodes as nothing, as Go leaves it after the warning `config.json`'s
    /// loader prints for it.
    pub fn from_value(dir: PathBuf, value: &Value) -> Result<Config, String> {
        let Value::Object(top) = value else { return Err("the configuration is not a JSON object".into()) };
        let extra_dirs = match top.get("cliPluginsExtraDirs") {
            Some(Value::Array(dirs)) => dirs.iter().filter_map(|d| d.as_str().map(PathBuf::from)).collect(),
            _ => Vec::new(),
        };
        let aliases = match top.get("aliases") {
            Some(Value::Object(m)) => m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect(),
            _ => BTreeMap::new(),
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

/// What a plugin says about itself (`docker-cli-plugin-metadata`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub schema_version: String,
    pub vendor: String,
    pub version: String,
    pub short_description: String,
    pub url: String,
    pub hidden: bool,
    /// `Features`: the optional contracts the plugin declares, as decoded
    /// JSON (`map[string]any`); `Null` when it declares none.
    pub features: Value,
}

/// One candidate plugin, valid or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub name: String,
    pub path: PathBuf,
    pub metadata: Metadata,
    /// Why this candidate is not a usable plugin, in the Docker CLI's words.
    pub error: Option<String>,
    /// `ShadowedPaths`: the later candidates of the same name it hides.
    pub shadowed: Vec<PathBuf>,
}

/// Whether a broken link counts as a plugin candidate: the Docker CLI keeps
/// one when debugging (`-D`, `DEBUG`), so the candidate fails its checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenLinks {
    Skip,
    Keep,
}

/// Every plugin name with its candidate paths, highest priority first.
fn candidates(dirs: &[PathBuf], broken: BrokenLinks) -> BTreeMap<String, Vec<PathBuf>> {
    let mut found: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                if broken == BrokenLinks::Skip && std::fs::metadata(entry.path()).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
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
fn validate(path: &Path) -> Plugin {
    let name = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(NAME_PREFIX)).unwrap_or_default().to_owned();
    let mut plugin = Plugin { name, path: path.to_owned(), metadata: Metadata::default(), error: None, shadowed: Vec::new() };
    if !is_valid_name(&plugin.name) {
        plugin.error = Some(format!("plugin candidate {:?} did not match {NAME_FORMAT:?}", plugin.name));
        return plugin;
    }
    if is_builtin(&plugin.name) {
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

pub fn exit_text(status: ExitStatus) -> String {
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

/// A `Metadata` field's member, matched as `encoding/json` matches it:
/// exactly, else ignoring case.
fn field<'a>(object: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a Value> {
    object.get(name).or_else(|| object.iter().find(|(k, _)| super::value::json_name_folds(k, name)).map(|(_, v)| v))
}

fn parse_metadata(raw: &[u8]) -> Result<Metadata, String> {
    let value: Value = super::value::unmarshal_serde(raw)?;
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
    let features = match field(o, "Features") {
        None | Some(Value::Null) => Value::Null,
        Some(v @ Value::Object(_)) => v.clone(),
        Some(v) => return Err(format!("json: cannot unmarshal {} into Go struct field Metadata.Features of type map[string]interface {{}}", json_kind(v))),
    };
    Ok(Metadata { schema_version: text("SchemaVersion")?, vendor: text("Vendor")?, version: text("Version")?, short_description: text("ShortDescription")?, url: text("URL")?, hidden, features })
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

/// `ListPlugins`: each name's first candidate on the search path, checked
/// as `newPlugin` checks it (the metadata of all fetched at once), with the
/// later candidates it shadows, in `sortorder`'s natural order of names.
pub fn list(config: &Config, broken: BrokenLinks) -> Vec<Plugin> {
    let found = candidates(&config.plugin_dirs(), broken);
    let mut plugins: Vec<Plugin> = std::thread::scope(|scope| {
        let checks: Vec<_> = found
            .values()
            .map(|paths| {
                scope.spawn(move || {
                    let mut plugin = validate(&paths[0]);
                    plugin.shadowed = paths[1..].to_vec();
                    plugin
                })
            })
            .collect();
        checks.into_iter().map(|check| check.join().expect("a plugin check does not panic")).collect()
    });
    plugins.sort_by(|a, b| natural_order(&a.name, &b.name));
    plugins
}

/// `sortorder.NaturalLess`: runs of digits compare as numbers, before any
/// other byte; fewer leading zeros first between equal numbers.
fn natural_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (da, db) = (a[i].is_ascii_digit(), b[j].is_ascii_digit());
        if da != db {
            return if da { Ordering::Less } else { Ordering::Greater };
        }
        if !da {
            if a[i] != b[j] {
                return a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
            continue;
        }
        while i < a.len() && a[i] == b'0' {
            i += 1;
        }
        while j < b.len() && b[j] == b'0' {
            j += 1;
        }
        let (start_a, start_b) = (i, j);
        while i < a.len() && a[i].is_ascii_digit() {
            i += 1;
        }
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        let order = (i - start_a).cmp(&(j - start_b)).then_with(|| a[start_a..i].cmp(&b[start_b..j])).then_with(|| start_a.cmp(&start_b));
        if order != Ordering::Equal {
            return order;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

/// The plugin a name refers to, valid or not, as the builder check looks
/// one up; `None` when there is no candidate at all.
pub fn get(config: &Config, name: &str, broken: BrokenLinks) -> Option<Plugin> {
    let mut found = candidates(&config.plugin_dirs(), broken);
    let paths = found.remove(name)?;
    Some(validate(&paths[0]))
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
        let plugin = validate(&path);
        return plugin.error.is_none().then_some(plugin);
    }
    None
}

/// The plugin a top-level command that is not a Docker command names, run;
/// `None` when there is none, which leaves the command unknown.
pub fn run_named(cli: &mut Cli, name: &str) -> Option<Result<(), Failure>> {
    let config = match before_any_command(cli) {
        Ok(config) => config,
        Err(failure) => return Some(Err(failure)),
    };
    let plugin = find(&config, name)?;
    let args = cli.argv.clone();
    Some(launch(cli, &plugin, &args, Vec::new(), &format!("docker {name}")))
}

/// `build`: `buildx build`, or the builder alias.
pub fn build(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    forward(cli, &["build"], args)
}

/// `image build`: `buildx build`.
pub fn image_build(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    forward(cli, &["image", "build"], args)
}

/// `builder`: `buildx`, so `builder prune` is `buildx prune`.
pub fn builder(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    forward(cli, &["builder"], args)
}

/// `bake`: `buildx bake`.
pub fn bake(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    forward(cli, &["bake"], args)
}

/// `system dial-stdio`: the client is made and pings first, as Docker's
/// `Client()` does, then the raw connection is relayed.
pub fn dial_stdio_command(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    if !args.is_empty() {
        let path = format!("{} system dial-stdio", cli.program);
        return Err(Failure::general(format!("{}: '{path}' accepts no arguments\n\nUsage:  {path}\n\nRun '{path} --help' for more information", cli.program)));
    }
    let api = cli.api()?;
    api.ping();
    let transport = api.transport().clone();
    dial_stdio(&transport).map_err(|e| Failure::general(e.to_string()))
}

/// What the Docker CLI checks before it runs any command: only a `builder`
/// alias, and a `DOCKER_BUILDKIT` that is a boolean. Gives the plugin
/// configuration, as the client read it from `config.json`.
pub fn before_any_command(cli: &mut Cli) -> Result<Config, Failure> {
    let config = cli.config.plugins.clone();
    check_aliases(&config.aliases).map_err(|e| Failure::general(e.to_string()))?;
    buildkit_env(&cli.env).map_err(|e| Failure::general(e.to_string()))?;
    Ok(config)
}

/// A build command handed to the builder plugin, as the Docker CLI hands
/// it; `words` are the command's own, before `args`. Where the Docker CLI
/// would use its legacy builder instead, this client fails: it has none.
fn forward(cli: &mut Cli, words: &[&str], args: &[String]) -> Result<(), Failure> {
    let config = before_any_command(cli)?;
    let buildkit = buildkit_env(&cli.env).map_err(|e| Failure::general(e.to_string()))?;
    let at = cli.argv.len() - args.len() - words.len();
    let command = cli.argv[at..].to_vec();
    let broken = if cli.debug_enabled() { BrokenLinks::Keep } else { BrokenLinks::Skip };
    let Some(forwarded) = forward_to_builder(&config, &command, buildkit, &cli.env, broken, &install_note(&cli.program)).map_err(|e| Failure::general(e.to_string()))? else {
        return Err(Failure::general(format!("{p}: {p} {} with the legacy builder is not implemented; it does not fall back to Docker", words.join(" "), p = cli.program)));
    };
    let mut env = Vec::new();
    if forwarded.builder_env {
        env.push(("BUILDX_BUILDER".to_owned(), cli.endpoint()?.context.clone()));
    }
    let mut argv = cli.argv[..at].to_vec();
    argv.extend(forwarded.command);
    let Some(plugin) = find(&config, &argv[at]) else {
        return Err(unknown_command(&cli.program, &argv[at]));
    };
    launch(cli, &plugin, &argv, env, forwarded.command_path)
}

/// Runs a plugin for the client: `DOCKER_HOST` names the ctrs socket when
/// the client chose it because nothing else was selected, so the plugin
/// reaches the same engine, and `-D` is `DEBUG=1`, as the Docker CLI sets it.
fn launch(cli: &mut Cli, plugin: &Plugin, args: &[String], mut env: Vec<(String, String)>, command_path: &str) -> Result<(), Failure> {
    let endpoint = cli.endpoint()?;
    if endpoint.source == Source::CtrsDefault {
        env.push(("DOCKER_HOST".to_owned(), endpoint.host.clone()));
    }
    if cli.globals.debug {
        env.push(("DEBUG".to_owned(), "1".to_owned()));
    }
    match run(plugin, args, &env, command_path, &cli.env) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::new(code, "")),
        Err(e) => Err(Failure::general(e.to_string())),
    }
}

/// Only `builder` may be aliased, and not to a builtin command.
fn check_aliases(aliases: &BTreeMap<String, String>) -> io::Result<()> {
    for (key, target) in aliases {
        if key != "builder" {
            return Err(io::Error::other(format!("not allowed to alias {key:?} (allowed: map[string]struct {{}}{{\"builder\":struct {{}}{{}}}})")));
        }
        if root_words(target).first().is_none_or(|word| is_builtin(word)) {
            return Err(io::Error::other(format!("not allowed to alias with builtin {} as target", super::opts::go_quote(target))));
        }
    }
    Ok(())
}

/// The command words cobra's `stripFlags` leaves of an alias target split
/// on spaces, against the root command's flags: no empty word, no flag,
/// no value of a flag that takes one, nothing after `--`. With none left,
/// `Find` lands on the root command itself, a builtin.
fn root_words(target: &str) -> Vec<&str> {
    const VALUE_LONG: [&str; 7] = ["config", "context", "host", "log-level", "tlscacert", "tlscert", "tlskey"];
    const BOOL_LONG: [&str; 5] = ["debug", "help", "tls", "tlsverify", "version"];
    const BOOL_SHORT: [&str; 3] = ["D", "h", "v"];
    let mut words = Vec::new();
    let mut args = target.split(' ');
    while let Some(word) = args.next() {
        let takes_value = if word == "--" {
            break;
        } else if let Some(long) = word.strip_prefix("--").filter(|_| !word.contains('=')) {
            VALUE_LONG.contains(&long) || !BOOL_LONG.contains(&long)
        } else if let Some(short) = word.strip_prefix('-').filter(|s| s.len() == 1 && !word.contains('=')) {
            !BOOL_SHORT.contains(&short)
        } else {
            if !word.is_empty() && !word.starts_with('-') {
                words.push(word);
            }
            continue;
        };
        if takes_value && args.next().is_none() {
            break;
        }
    }
    words
}

/// `DOCKER_BUILDKIT`, read as Go's `strconv.ParseBool` reads it.
fn buildkit_env(env: &Environment) -> io::Result<Option<bool>> {
    match env.get_os("DOCKER_BUILDKIT") {
        None => Ok(None),
        Some(v) => {
            let v = v.to_string_lossy();
            parse_bool(&v).map(Some).ok_or_else(|| io::Error::other(format!("DOCKER_BUILDKIT environment variable expects boolean value: strconv.ParseBool: parsing {v:?}: invalid syntax")))
        }
    }
}

pub fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// A build command as the builder plugin's command.
#[derive(Debug, PartialEq, Eq)]
struct Forwarded {
    command: Vec<String>,
    /// Whether to name the current context's builder in `BUILDX_BUILDER`.
    builder_env: bool,
    /// The command path the Docker CLI's telemetry names.
    command_path: &'static str,
}

/// Docker's error for a top-level command that is neither built in nor a
/// plugin, with [`install_note`] after it for a plugin ctrs's installation
/// supplies.
pub fn unknown_command(program: &str, name: &str) -> Failure {
    let mut message = format!("{program}: unknown command: {program} {name}\n\nRun '{program} --help' for more information");
    if INSTALLED_PLUGINS.contains(&name) {
        message.push('\n');
        message.push_str(&install_note(program));
    }
    Failure::general(message)
}

/// Where a build command goes: to the builder plugin (`buildx`, or the
/// `builder` alias), or, as `None`, to the legacy builder. `note` follows
/// Docker's words wherever they send the user to Docker's documentation
/// for buildx.
fn forward_to_builder(config: &Config, command: &[String], buildkit: Option<bool>, env: &Environment, broken: BrokenLinks, note: &str) -> io::Result<Option<Forwarded>> {
    let mut disabled = buildkit == Some(false);
    let mut use_builder = buildkit == Some(true);
    if disabled && command.first().is_some_and(|c| c == "bake") {
        disabled = false;
    }
    let alias = config.aliases.get("builder");
    let use_alias = alias.is_some();
    use_builder |= use_alias;
    let alias = alias.map_or("buildx", String::as_str);
    let Some((replacement, command_path)) = builder_command(command, alias) else { return Ok(None) };
    if disabled {
        eprint!("{BUILDKIT_DISABLED_WARNING}\n\n");
        return Ok(None);
    }
    let problem = match get(config, alias, broken) {
        None => Some(None),
        Some(p) => p.error.map(Some),
    };
    if let Some(problem) = problem {
        let with_cause = |msg: &str| match &problem {
            Some(cause) => format!("{cause}\n\n{msg}\n{note}"),
            None => format!("{msg}\n{note}"),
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
    let builder_env = !use_alias && !names_builder(command, env.get("BUILDX_BUILDER"));
    Ok(Some(Forwarded { command: replacement, builder_env, command_path }))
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
pub fn dial_stdio(transport: &super::transport::Transport) -> io::Result<()> {
    let conn = transport.dialer().connect(None).map_err(|e| io::Error::other(format!("failed to open the raw stream connection: {}", e.text())))?;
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
fn copy_stdin(conn: &super::transport::Conn, stop: &UnixStream) -> io::Result<()> {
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
fn copy_flushed(mut from: &super::transport::Conn, out: &mut impl Write) -> io::Result<()> {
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
/// directory, or the first executable of that name on `PATH`. Its directory
/// is resolved, so the path reads plainly; the name stays the link's.
fn absolute_command(name: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let cwd = std::env::current_dir().ok()?;
    let found = if name.components().count() > 1 {
        cwd.join(name)
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| cwd.join(d).join(name))
            .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))?
    };
    Some(found.parent()?.canonicalize().ok()?.join(found.file_name()?))
}

/// Termination signals and child exits, noted while a plugin runs.
const NOTED_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGCHLD];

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
    address: std::ffi::OsString,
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
        Ok(CancelSocket { listener: Some(listener), connections: Vec::new(), path: None, address: format!("@{name}").into() })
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
                    let address = path.clone().into_os_string();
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
fn resource_attributes(command_path: &str, theirs: Option<&str>) -> String {
    let mut value = String::new();
    for b in command_path.bytes() {
        if matches!(b, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E) && b != b'%' {
            value.push(b as char);
        } else {
            value.push_str(&format!("%{b:02X}"));
        }
    }
    let ours = format!("docker.cli.cobra.command_path={value}");
    match theirs.map(str::trim) {
        Some(theirs) if !theirs.is_empty() => format!("{theirs},{ours}"),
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
pub fn run(plugin: &Plugin, args: &[String], env: &[(String, String)], command_path: &str, client_env: &Environment) -> io::Result<u8> {
    let reentry = reentry_executable()?;
    let (_handlers, mut notes) = signals::Handlers::install(&NOTED_SIGNALS)?;
    let mut socket = CancelSocket::open()?;
    let mut cmd = Command::new(&plugin.path);
    cmd.args(args).env(REEXEC_ENV, &reentry).env(RESOURCE_ATTRIBUTES_ENV, resource_attributes(command_path, client_env.get(RESOURCE_ATTRIBUTES_ENV))).env(SOCKET_ENV, &socket.address).envs(env.iter().map(|(k, v)| (k, v)));
    let mut child = cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("fork/exec {}: {}", plugin.path.display(), errno_text(&e))))?;
    let mut watch = Watch { terminal: io::stdout().is_terminal(), terminations: 0, killed: false };
    let status = match watch.until_exit(&mut child, &mut notes, &mut socket) {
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
    fn until_exit(&mut self, child: &mut std::process::Child, notes: &mut signals::Notes, socket: &mut CancelSocket) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            let listener = socket.listener.as_ref().map_or(-1, |l| l.as_raw_fd());
            let mut fds = [libc::pollfd { fd: notes.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: listener, events: libc::POLLIN, revents: 0 }];
            // SAFETY: poll on two pollfd entries owned by this frame; a negative fd is skipped.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            socket.accept();
            while let Some(sig) = notes.try_next() {
                if sig != libc::SIGCHLD {
                    self.terminated(child, socket);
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
        plugin(&d.join("cfg/cli-plugins"), "probe", r#"{"SchemaVersion":"0.1.0","Vendor":"cfg"}"#);
        let found = find(&cfg, "probe").unwrap();
        assert_eq!((found.path.as_path(), found.metadata.vendor.as_str()), (ours.as_path(), "extra"));
        assert_eq!(get(&cfg, "probe", BrokenLinks::Skip).unwrap().path, ours);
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
        assert_eq!(get(&cfg, "probe", BrokenLinks::Skip).unwrap().error.as_deref(), Some("plugin metadata does not define a vendor"));
    }

    #[test]
    fn a_broken_link_is_passed_over_unless_debugging() {
        let d = scratch("broken");
        let cfg = config(&d);
        std::fs::create_dir_all(d.join("extra")).unwrap();
        let link = d.join("extra/docker-probe");
        std::os::unix::fs::symlink(d.join("nowhere"), &link).unwrap();
        let good = plugin(&d.join("cfg/cli-plugins"), "probe", GOOD);
        assert_eq!(find(&cfg, "probe").unwrap().path, good);
        assert_eq!(get(&cfg, "probe", BrokenLinks::Skip).unwrap().path, good);
        let debugged = get(&cfg, "probe", BrokenLinks::Keep).unwrap();
        assert_eq!(debugged.path, link);
        assert_eq!(debugged.error.as_deref(), Some(format!("failed to fetch metadata: fork/exec {}: no such file or directory", link.display()).as_str()));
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
        let error = |name: &str| get(&cfg, name, BrokenLinks::Skip).unwrap().error;
        for (name, _, want) in cases {
            assert_eq!(error(name).as_deref(), *want, "{name}");
            assert_eq!(find(&cfg, name).is_some(), want.is_none(), "{name} runs only when valid");
        }
        assert_eq!(error("Upper").as_deref(), Some(r#"plugin candidate "Upper" did not match "^[a-z][a-z0-9]*$""#));
        assert_eq!(find(&cfg, "Upper"), None);
        assert_eq!(error("noexec").as_deref(), Some(format!("failed to fetch metadata: fork/exec {}: permission denied", dir.join("docker-noexec").display()).as_str()));
        assert_eq!(error("fails").as_deref(), Some("failed to fetch metadata: exit status 3"));
        assert_eq!(get(&cfg, "lower", BrokenLinks::Skip).unwrap().metadata.vendor, "t");
        assert_eq!(get(&cfg, "absent", BrokenLinks::Skip), None);
    }

    #[test]
    fn config_reads_extra_dirs_and_aliases_as_go_decodes_them() {
        let config = |text: &str| Config::from_value(PathBuf::from("/c"), &super::super::configfile::decode_serde(text.as_bytes()).unwrap()).unwrap();
        let c = config(r#"{"cliPluginsExtraDirs": ["/a", "/b"], "aliases": {"builder": "buildx"}, "auths": {}}"#);
        assert_eq!(c.extra_dirs, [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(c.aliases.get("builder").map(String::as_str), Some("buildx"));
        assert_eq!(config(r#"{"clipluginsextradirs": ["/x"]}"#).extra_dirs, [PathBuf::from("/x")]);
        let wrong = config(r#"{"cliPluginsExtraDirs": "/a", "aliases": {"builder": 1, "x": "y"}}"#);
        assert!(wrong.extra_dirs.is_empty(), "Go leaves a field of the wrong JSON kind empty");
        assert_eq!(wrong.aliases.into_iter().collect::<Vec<_>>(), [("builder".to_owned(), String::new()), ("x".to_owned(), "y".to_owned())], "a map element of the wrong kind is its zero value");
        assert_eq!(config(r#"{"cliPluginsExtraDirs": [1, "/b"]}"#).extra_dirs, [PathBuf::new(), PathBuf::from("/b")], "a list item of the wrong kind is its zero value");
        let merged = config(r#"{"ALIASES": {"builder": "buildx"}, "aliases": {"x": "y"}}"#);
        assert_eq!(merged.aliases.len(), 2, "members of one map field add to its map");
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
        assert_eq!(resource_attributes("docker compose", None), "docker.cli.cobra.command_path=docker%20compose");
        assert_eq!(resource_attributes("a,b;c%", Some(" x=y ")), "x=y,docker.cli.cobra.command_path=a%2Cb%3Bc%25");
    }

    #[test]
    fn the_cancellation_socket_ends_its_connections_on_close() {
        let mut socket = CancelSocket::open().unwrap();
        #[cfg(target_os = "linux")]
        let mut conn = {
            use std::os::linux::net::SocketAddrExt;
            let address = socket.address.to_str().unwrap();
            assert!(address.starts_with("@docker_cli_"));
            UnixStream::connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(&address.as_bytes()[1..]).unwrap()).unwrap()
        };
        #[cfg(not(target_os = "linux"))]
        let mut conn = UnixStream::connect(&socket.address).unwrap();
        let address = socket.address.to_str().unwrap();
        assert_eq!(address.len(), address.rfind("docker_cli_").unwrap() + "docker_cli_".len() + 32);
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
