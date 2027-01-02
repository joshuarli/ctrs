//! `ctrs client`: an independent Docker-compatible client of the public
//! Docker Engine API. Docker CLI 29.10.0 is its behavior oracle; it never
//! runs a `docker` executable. See `docs/client-compatibility.md`.
//!
//! [`main`] is the entry point. It parses the global options
//! ([`parse_globals`]), builds a [`Cli`] whose endpoint
//! ([`endpoint::resolve`]) and API connection ([`api::Api`]) resolve on
//! first use, and runs the command named in [`COMMANDS`].

pub mod api;
mod archive;
mod auth;
mod base64;
pub mod certs;
mod commands;
pub(crate) use archive::write_file;
pub(crate) use commands::tar::{Kind as TarKind, Reader as TarReader, TarStream};
mod configfile;
mod container_ops;
mod context;
mod context_store;
pub mod endpoint;
pub mod flags;
pub mod format;
mod gofmt;
mod gomethod;
mod gourl;
mod gotime;
mod gotype;
mod gotypes;
mod hooks;
mod image;
mod images;
mod info;
mod inspect;
mod log;
mod login;
mod manifest;
mod network;
mod opts;
pub mod plugins;
mod progress;
mod prune;
mod ps;
mod reference;
mod registry_client;
mod search;
pub(crate) mod signals;
mod ssh;
pub mod streams;
mod system;
pub mod tabwriter;
pub mod template;
mod transfer;
pub mod transport;
mod tui;
mod units;
pub mod value;
mod version;
mod volume;

use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use api::Api;
use endpoint::Endpoint;
use flags::Spec;

/// How the process ends after a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(u8),
    /// This status at once, as the Docker CLI's `os.Exit` from `Client()`
    /// ends it after `Failed to initialize`: no plugin hook runs.
    Abort(u8),
    /// Die by this signal, as Docker does on a write to a closed stdout.
    Signal(i32),
}

/// A failed command: the message printed on stderr (nothing when empty)
/// and the exit status.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub exit: Exit,
    pub message: String,
}

impl Failure {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Failure { exit: Exit::Code(code), message: message.into() }
    }

    /// Docker's ordinary failure, status 1.
    pub fn general(message: impl Into<String>) -> Self {
        Failure::new(1, message)
    }

    /// `Failed to initialize: DETAIL`, status 1: the client could not be
    /// made, and the run ends there, as the Docker CLI's `Client()` exits.
    pub fn initialize(detail: impl std::fmt::Display) -> Self {
        Failure { exit: Exit::Abort(1), message: format!("Failed to initialize: {detail}") }
    }

    /// A usage error (status 125) with Docker's usage footer for the
    /// command whose usage line is `usage` and whose path is `path`.
    pub fn usage(error: &str, usage: &str, path: &str) -> Self {
        Failure::new(125, format!("{error}\n\nUsage:  {usage}\n\nRun '{path} --help' for more information"))
    }

    fn broken_pipe() -> Self {
        Failure { exit: Exit::Signal(libc::SIGPIPE), message: String::new() }
    }
}

/// The environment variables a command reads, captured once.
#[derive(Clone, Debug, Default)]
pub struct Environment(Vec<(OsString, OsString)>);

impl Environment {
    pub fn capture() -> Self {
        Environment(std::env::vars_os().collect())
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Environment(pairs.into_iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect())
    }

    /// A variable's value as a path or other bytes; an empty value counts
    /// as unset, as Docker reads every variable it uses.
    pub fn get_os(&self, name: &str) -> Option<&OsStr> {
        self.0.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_os_str()).filter(|v| !v.is_empty())
    }

    /// A variable's value as text; a value that is not UTF-8 counts as
    /// unset.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.get_os(name).and_then(OsStr::to_str)
    }
}

/// The global options, given before the command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalOptions {
    pub config: Option<String>,
    pub context: Option<String>,
    pub debug: bool,
    pub host: Option<String>,
    pub log_level: Option<String>,
    /// `--tls` and `--tlsverify` as given; `None` when not given, so
    /// `DOCKER_TLS` and `DOCKER_TLS_VERIFY` supply them.
    pub tls: Option<bool>,
    pub tls_verify: Option<bool>,
    pub tls_ca_cert: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub version: bool,
    pub help: bool,
}

const GLOBAL_FLAGS: &[Spec] = &[
    Spec::value("config", None, "string"),
    Spec::value("context", Some('c'), "string"),
    Spec::bool("debug", Some('D')),
    Spec::value("host", Some('H'), "string"),
    Spec::value("log-level", Some('l'), "string"),
    Spec::bool("tls", None),
    Spec::value("tlscacert", None, "string"),
    Spec::value("tlscert", None, "string"),
    Spec::value("tlskey", None, "string"),
    Spec::bool("tlsverify", None),
    Spec::bool("version", Some('v')),
];

/// Parses the global options up to the command name, as Docker's
/// `HandleGlobalFlags` does: flags are not interspersed, so everything from
/// the first argument that is not a flag (or after `--`) is returned
/// untouched. `program` names the client in usage errors.
pub fn parse_globals(program: &str, args: &[String]) -> Result<(GlobalOptions, Vec<String>), Failure> {
    let usage = format!("{program} [OPTIONS] COMMAND [ARG...]");
    let parsed = flags::parse(GLOBAL_FLAGS, args, false).map_err(|e| Failure::usage(&e, &usage, program))?;
    let hosts = parsed.all("host");
    if let Some(second) = hosts.get(1) {
        return Err(Failure::usage(&format!("invalid argument {} for \"-H, --host\" flag: specify only one -H", template::go_quote(second)), &usage, program));
    }
    let globals = GlobalOptions {
        config: parsed.last("config").map(str::to_owned),
        context: parsed.last("context").map(str::to_owned).filter(|c| !c.is_empty()),
        debug: parsed.bool("debug"),
        host: hosts.first().map(|h| (*h).to_owned()),
        log_level: parsed.last("log-level").map(str::to_owned),
        tls: parsed.is_set("tls").then(|| parsed.bool("tls")),
        tls_verify: parsed.is_set("tlsverify").then(|| parsed.bool("tlsverify")),
        tls_ca_cert: parsed.last("tlscacert").map(str::to_owned),
        tls_cert: parsed.last("tlscert").map(str::to_owned),
        tls_key: parsed.last("tlskey").map(str::to_owned),
        version: parsed.bool("version"),
        help: parsed.help,
    };
    Ok((globals, parsed.args))
}

/// The parts of `config.json` this client reads.
#[derive(Clone, Debug, Default)]
pub struct ConfigFile {
    pub ps_format: Option<String>,
    pub images_format: Option<String>,
    /// The Docker Hub user name `info` prints, from the `auths` entry for
    /// `https://index.docker.io/v1/`.
    pub index_username: Option<String>,
    /// The plugin settings: the directory, `cliPluginsExtraDirs` and
    /// `aliases`.
    pub plugins: plugins::Config,
    /// `HttpHeaders`, sent with every request.
    pub http_headers: Vec<(String, String)>,
    /// `currentContext`: the context used when no option or variable
    /// selects one.
    pub current_context: Option<String>,
    /// The `ConfigFile` fields as Go decodes them, by their JSON names, for
    /// the settings other commands read (`networksFormat`, `pruneFilters`,
    /// `detachKeys`, `proxies`); `Null` when there is no readable file.
    pub document: serde_json::Value,
}

/// One invocation: options, environment, configuration, and the engine
/// connection, made on first use.
pub struct Cli {
    /// The client's name in usage and help text: `ctrs client`.
    pub program: String,
    /// The arguments after the program name, unchanged.
    pub argv: Vec<String>,
    pub globals: GlobalOptions,
    pub env: Environment,
    pub config_dir: PathBuf,
    pub config: ConfigFile,
    endpoint: Option<Endpoint>,
    api: Option<Api>,
    /// The command this run invoked, for the plugin hooks after it.
    pub invoked: Option<hooks::Invoked>,
}

impl Cli {
    /// The selected endpoint; resolving it reads no socket.
    pub fn endpoint(&mut self) -> Result<&Endpoint, Failure> {
        if self.endpoint.is_none() {
            let endpoint = endpoint::resolve(&self.globals, &self.env, &self.config_dir, self.config.current_context.as_deref(), crate::client::socket)?;
            self.endpoint = Some(endpoint);
        }
        Ok(self.endpoint.as_ref().expect("resolved above"))
    }

    /// The engine API, negotiated on its first request. Creating it fails
    /// as the Docker CLI's `Client()` does ([`Api::new`]).
    pub fn api(&mut self) -> Result<&mut Api, Failure> {
        if self.api.is_none() {
            let endpoint = self.endpoint()?.clone();
            let headers = match self.env.get("DOCKER_CUSTOM_HEADERS") {
                Some(value) => custom_headers(value),
                None => Ok(self.config.http_headers.clone()),
            };
            let api = Api::new(&endpoint, &self.config_dir, &self.env, headers, self.env.get("DOCKER_API_VERSION"))?;
            self.api = Some(api);
        }
        Ok(self.api.as_mut().expect("connected above"))
    }

    /// Docker's `debug.IsEnabled`: `-D`, or a `DEBUG` the environment
    /// already has.
    pub fn debug_enabled(&self) -> bool {
        self.globals.debug || self.env.get_os("DEBUG").is_some()
    }

    /// Writes to stdout. A closed stdout ends the process by SIGPIPE.
    pub fn out(&mut self, text: &str) -> Result<(), Failure> {
        write_or_pipe(&mut io::stdout().lock(), text.as_bytes())
    }

    pub fn out_bytes(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        write_or_pipe(&mut io::stdout().lock(), bytes)
    }

    /// Writes to stderr.
    pub fn err(&mut self, text: &str) -> Result<(), Failure> {
        write_or_pipe(&mut io::stderr().lock(), text.as_bytes())
    }
}

fn write_or_pipe(out: &mut impl Write, bytes: &[u8]) -> Result<(), Failure> {
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(Failure::broken_pipe()),
        Err(e) => Err(Failure::general(errno_text(&e))),
    }
}

/// How many arguments a command accepts, as its cobra `Args` validator
/// states it.
#[derive(Clone, Copy, Debug)]
pub enum Arity {
    None,
    AtMost(usize),
    AtLeast(usize),
    /// The Docker CLI's `cli.ExactArgs`.
    Exactly(usize),
    /// `cli.RequiresRangeArgs`.
    Between(usize, usize),
    /// cobra's own `cobra.ExactArgs`, which prints no usage.
    CobraExactly(usize),
}

/// A native command's grammar and help.
pub struct CommandSpec {
    /// The command path after the program: `ps`, `container ls`.
    pub path: &'static str,
    /// The usage line after the program: `ps [OPTIONS]`.
    pub usage: &'static str,
    /// Help after the usage line: the description, aliases and options.
    pub help: &'static str,
    pub flags: &'static [Spec],
    pub arity: Arity,
    /// `false` stops flag parsing at the first argument (`run IMAGE ...`).
    pub interspersed: bool,
    /// Help for an engine below an API version: `(version, help)`. Docker
    /// hides flags the negotiated version does not support, so its help
    /// asks the engine first.
    pub older_help: Option<(&'static str, &'static str)>,
}

/// Parses a native command's arguments. Returns `None` after printing its
/// help for `--help`/`-h`; errors are Docker's usage errors. For the plugin
/// hooks it records the command, and once its arguments are accepted the
/// values Docker's commands give their flags as they begin to run:
/// `context ls` formats as a table, and `ps` takes `config.json`'s
/// `psFormat`, when no format is given.
pub fn parse_command(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<Option<flags::Parsed>, Failure> {
    let program = cli.program.clone();
    let usage = format!("{program} {}", spec.usage.replace("{program}", &program));
    let path = format!("{program} {}", spec.path);
    cli.invoked = Some(hooks::Invoked::Command { path: spec.path.to_owned(), specs: spec.flags, help: spec.help, parsed: None, set: Vec::new() });
    let parsed = flags::parse(spec.flags, args, spec.interspersed).map_err(|e| Failure::usage(&e, &usage, &path))?;
    cli.invoked = Some(hooks::Invoked::Command { path: spec.path.to_owned(), specs: spec.flags, help: spec.help, parsed: Some(parsed.clone()), set: Vec::new() });
    if parsed.help {
        let deprecated = "Flag shorthand -h has been deprecated, use --help\n".repeat(args.iter().filter(|a| a.as_str() == "-h").count());
        let mut help = spec.help;
        if let Some((version, older)) = spec.older_help
            && let Ok(api) = cli.api()
        {
            api.ping();
            if api::version_less(api.version(), version) {
                help = older;
            }
        }
        let text = format!("{deprecated}Usage:  {usage}\n\n{}", help.replace("{program}", &program));
        cli.out(&text)?;
        return Ok(None);
    }
    let n = parsed.args.len();
    let error = match spec.arity {
        Arity::None if n > 0 => Some(format!("{program}: '{path}' accepts no arguments\n\nUsage:  {usage}\n\nRun '{path} --help' for more information")),
        Arity::AtMost(max) if n > max => Some(format!("{program}: '{path}' requires at most {max} argument{}\n\nUsage:  {usage}\n\nRun '{path} --help' for more information", if max == 1 { "" } else { "s" })),
        Arity::AtLeast(min) if n < min => Some(format!("{program}: '{path}' requires at least {min} argument{}\n\nUsage:  {usage}\n\nSee '{path} --help' for more information", if min == 1 { "" } else { "s" })),
        Arity::Exactly(want) if n != want => Some(format!("{program}: '{path}' requires {want} argument{}\n\nUsage:  {usage}\n\nRun '{path} --help' for more information", if want == 1 { "" } else { "s" })),
        Arity::Between(min, max) if n < min || n > max => Some(format!("{program}: '{path}' requires at least {min} and at most {max} argument{}\n\nUsage:  {usage}\n\nRun '{path} --help' for more information", if max == 1 { "" } else { "s" })),
        Arity::CobraExactly(want) if n != want => Some(format!("accepts {want} arg(s), received {n}")),
        Arity::None | Arity::AtMost(_) | Arity::AtLeast(_) | Arity::Exactly(_) | Arity::Between(..) | Arity::CobraExactly(_) => None,
    };
    if let Some(message) = error {
        return Err(Failure::general(message));
    }
    let format_given = parsed.last("format").is_some_and(|f| !f.is_empty());
    let set = match spec.path {
        "context ls" if !format_given => vec![("format", "table".to_owned())],
        "ps" | "container ls" if !format_given => vec![("format", cli.config.ps_format.clone().unwrap_or_default())],
        _ => Vec::new(),
    };
    if let Some(hooks::Invoked::Command { set: ran, .. }) = cli.invoked.as_mut() {
        *ran = set;
    }
    Ok(Some(parsed))
}

/// A command's implementation; `args` follow its name.
pub type Handler = fn(&mut Cli, &[String]) -> Result<(), Failure>;

/// How a Docker command is served.
#[derive(Clone, Copy)]
pub enum Serve {
    Native(Handler),
    /// A management command and its subcommands.
    Group(&'static [Command]),
    /// A Docker command this client does not implement yet. It fails
    /// explicitly; it is never delegated.
    Missing,
}

/// Where Docker's help lists a top-level command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Common,
    Management,
    Swarm,
    Other,
    Hidden,
}

#[derive(Clone, Copy)]
pub struct Command {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub section: Section,
    pub serve: Serve,
}

const fn missing(name: &'static str, section: Section, summary: &'static str) -> Command {
    Command { name, aliases: &[], summary, section, serve: Serve::Missing }
}

const fn group(name: &'static str, section: Section, summary: &'static str, commands: &'static [Command]) -> Command {
    Command { name, aliases: &[], summary, section, serve: Serve::Group(commands) }
}

const CONTAINER: &[Command] = &[
    Command { name: "attach", aliases: &[], summary: "Attach local standard input, output, and error streams to a running container", section: Section::Other, serve: Serve::Native(commands::container_attach) },
    Command { name: "commit", aliases: &[], summary: "Create a new image from a container's changes", section: Section::Other, serve: Serve::Native(container_ops::container_commit) },
    Command { name: "cp", aliases: &[], summary: "Copy files/folders between a container and the local filesystem", section: Section::Other, serve: Serve::Native(commands::container_cp) },
    Command { name: "create", aliases: &[], summary: "Create a new container", section: Section::Other, serve: Serve::Native(commands::container_create) },
    Command { name: "diff", aliases: &[], summary: "Inspect changes to files or directories on a container's filesystem", section: Section::Other, serve: Serve::Native(container_ops::container_diff) },
    Command { name: "exec", aliases: &[], summary: "Execute a command in a running container", section: Section::Other, serve: Serve::Native(commands::container_exec) },
    Command { name: "export", aliases: &[], summary: "Export a container's filesystem as a tar archive", section: Section::Other, serve: Serve::Native(archive::container_export) },
    Command { name: "inspect", aliases: &[], summary: "Display detailed information on one or more containers", section: Section::Other, serve: Serve::Native(inspect::run_container) },
    Command { name: "kill", aliases: &[], summary: "Kill one or more running containers", section: Section::Other, serve: Serve::Native(commands::container_kill) },
    Command { name: "logs", aliases: &[], summary: "Fetch the logs of a container", section: Section::Other, serve: Serve::Native(commands::container_logs) },
    Command { name: "ls", aliases: &["ps", "list"], summary: "List containers", section: Section::Other, serve: Serve::Native(ps::run_ls) },
    Command { name: "pause", aliases: &[], summary: "Pause all processes within one or more containers", section: Section::Other, serve: Serve::Native(container_ops::container_pause) },
    Command { name: "port", aliases: &[], summary: "List port mappings or a specific mapping for the container", section: Section::Other, serve: Serve::Native(container_ops::container_port) },
    Command { name: "prune", aliases: &[], summary: "Remove all stopped containers", section: Section::Other, serve: Serve::Native(container_ops::container_prune) },
    Command { name: "rename", aliases: &[], summary: "Rename a container", section: Section::Other, serve: Serve::Native(container_ops::container_rename) },
    Command { name: "restart", aliases: &[], summary: "Restart one or more containers", section: Section::Other, serve: Serve::Native(commands::container_restart) },
    Command { name: "rm", aliases: &["remove"], summary: "Remove one or more containers", section: Section::Other, serve: Serve::Native(commands::container_rm) },
    Command { name: "run", aliases: &[], summary: "Create and run a new container from an image", section: Section::Other, serve: Serve::Native(commands::container_run) },
    Command { name: "start", aliases: &[], summary: "Start one or more stopped containers", section: Section::Other, serve: Serve::Native(commands::container_start) },
    Command { name: "stats", aliases: &[], summary: "Display a live stream of container(s) resource usage statistics", section: Section::Other, serve: Serve::Native(commands::container_stats) },
    Command { name: "stop", aliases: &[], summary: "Stop one or more running containers", section: Section::Other, serve: Serve::Native(commands::container_stop) },
    Command { name: "top", aliases: &[], summary: "Display the running processes of a container", section: Section::Other, serve: Serve::Native(container_ops::container_top) },
    Command { name: "unpause", aliases: &[], summary: "Unpause all processes within one or more containers", section: Section::Other, serve: Serve::Native(container_ops::container_unpause) },
    Command { name: "update", aliases: &[], summary: "Update configuration of one or more containers", section: Section::Other, serve: Serve::Native(container_ops::container_update) },
    Command { name: "wait", aliases: &[], summary: "Block until one or more containers stop, then print their exit codes", section: Section::Other, serve: Serve::Native(commands::container_wait) },
];

const IMAGE: &[Command] = &[
    Command { name: "build", aliases: &[], summary: "Build an image from a Dockerfile", section: Section::Other, serve: Serve::Native(plugins::image_build) },
    Command { name: "history", aliases: &[], summary: "Show the history of an image", section: Section::Other, serve: Serve::Native(image::image_history) },
    Command { name: "import", aliases: &[], summary: "Import the contents from a tarball to create a filesystem image", section: Section::Other, serve: Serve::Native(archive::image_import) },
    Command { name: "inspect", aliases: &[], summary: "Display detailed information on one or more images", section: Section::Other, serve: Serve::Native(inspect::run_image) },
    Command { name: "load", aliases: &[], summary: "Load an image from a tar archive or STDIN", section: Section::Other, serve: Serve::Native(archive::image_load) },
    Command { name: "ls", aliases: &["list"], summary: "List images", section: Section::Other, serve: Serve::Native(images::run_ls) },
    Command { name: "prune", aliases: &[], summary: "Remove unused images", section: Section::Other, serve: Serve::Native(image::image_prune) },
    Command { name: "pull", aliases: &[], summary: "Download an image from a registry", section: Section::Other, serve: Serve::Native(transfer::image_pull) },
    Command { name: "push", aliases: &[], summary: "Upload an image to a registry", section: Section::Other, serve: Serve::Native(transfer::image_push) },
    Command { name: "rm", aliases: &["rmi", "remove"], summary: "Remove one or more images", section: Section::Other, serve: Serve::Native(image::image_rm) },
    Command { name: "save", aliases: &[], summary: "Save one or more images to a tar archive (streamed to STDOUT by default)", section: Section::Other, serve: Serve::Native(archive::image_save) },
    Command { name: "tag", aliases: &[], summary: "Create a tag TARGET_IMAGE that refers to SOURCE_IMAGE", section: Section::Other, serve: Serve::Native(image::image_tag) },
];

const SYSTEM: &[Command] = &[
    Command { name: "dial-stdio", aliases: &[], summary: "Proxy the stdio stream to the daemon connection. Should not be invoked manually.", section: Section::Hidden, serve: Serve::Native(plugins::dial_stdio_command) },
    Command { name: "df", aliases: &[], summary: "Show docker disk usage", section: Section::Other, serve: Serve::Native(system::df) },
    Command { name: "events", aliases: &[], summary: "Get real time events from the server", section: Section::Other, serve: Serve::Native(system::system_events) },
    Command { name: "info", aliases: &[], summary: "Display system-wide information", section: Section::Other, serve: Serve::Native(info::run_system) },
    Command { name: "prune", aliases: &[], summary: "Remove unused data", section: Section::Other, serve: Serve::Native(system::prune) },
];

const CONTEXT: &[Command] = &[
    Command { name: "create", aliases: &[], summary: "Create a context", section: Section::Other, serve: Serve::Native(context::create) },
    Command { name: "export", aliases: &[], summary: "Export a context to a tar archive FILE or a tar stream on STDOUT.", section: Section::Other, serve: Serve::Native(context::export) },
    Command { name: "import", aliases: &[], summary: "Import a context from a tar or zip file", section: Section::Other, serve: Serve::Native(context::import) },
    Command { name: "inspect", aliases: &[], summary: "Display detailed information on one or more contexts", section: Section::Other, serve: Serve::Native(context::inspect) },
    Command { name: "ls", aliases: &["list"], summary: "List contexts", section: Section::Other, serve: Serve::Native(context::ls) },
    Command { name: "rm", aliases: &["remove"], summary: "Remove one or more contexts", section: Section::Other, serve: Serve::Native(context::rm) },
    Command { name: "show", aliases: &[], summary: "Print the name of the current context", section: Section::Other, serve: Serve::Native(context::show) },
    Command { name: "update", aliases: &[], summary: "Update a context", section: Section::Other, serve: Serve::Native(context::update) },
    Command { name: "use", aliases: &[], summary: "Set the default docker context", section: Section::Other, serve: Serve::Native(context::use_context) },
];

const NETWORK: &[Command] = &[
    Command { name: "connect", aliases: &[], summary: "Connect a container to a network", section: Section::Other, serve: Serve::Native(network::connect) },
    Command { name: "create", aliases: &[], summary: "Create a network", section: Section::Other, serve: Serve::Native(network::create) },
    Command { name: "disconnect", aliases: &[], summary: "Disconnect a container from a network", section: Section::Other, serve: Serve::Native(network::disconnect) },
    Command { name: "inspect", aliases: &[], summary: "Display detailed information on one or more networks", section: Section::Other, serve: Serve::Native(network::inspect) },
    Command { name: "ls", aliases: &["list"], summary: "List networks", section: Section::Other, serve: Serve::Native(network::ls) },
    Command { name: "prune", aliases: &[], summary: "Remove all unused networks", section: Section::Other, serve: Serve::Native(network::prune) },
    Command { name: "rm", aliases: &["remove"], summary: "Remove one or more networks", section: Section::Other, serve: Serve::Native(network::rm) },
];

const VOLUME: &[Command] = &[
    Command { name: "create", aliases: &[], summary: "Create a volume", section: Section::Other, serve: Serve::Native(volume::create) },
    Command { name: "inspect", aliases: &[], summary: "Display detailed information on one or more volumes", section: Section::Other, serve: Serve::Native(volume::inspect) },
    Command { name: "ls", aliases: &["list"], summary: "List volumes", section: Section::Other, serve: Serve::Native(volume::ls) },
    Command { name: "prune", aliases: &[], summary: "Remove unused local volumes", section: Section::Other, serve: Serve::Native(volume::prune) },
    Command { name: "rm", aliases: &["remove"], summary: "Remove one or more volumes", section: Section::Other, serve: Serve::Native(volume::rm) },
    Command { name: "update", aliases: &[], summary: "Update a volume (cluster volumes only)", section: Section::Other, serve: Serve::Native(volume::update) },
];

/// Every top-level command of Docker CLI 29.10.0, in its help order. A name
/// that is not here is not a Docker built-in.
pub const COMMANDS: &[Command] = &[
    Command { name: "run", aliases: &[], summary: "Create and run a new container from an image", section: Section::Common, serve: Serve::Native(commands::run) },
    Command { name: "exec", aliases: &[], summary: "Execute a command in a running container", section: Section::Common, serve: Serve::Native(commands::exec) },
    Command { name: "ps", aliases: &[], summary: "List containers", section: Section::Common, serve: Serve::Native(ps::run) },
    Command { name: "build", aliases: &[], summary: "Build an image from a Dockerfile", section: Section::Common, serve: Serve::Native(plugins::build) },
    Command { name: "pull", aliases: &[], summary: "Download an image from a registry", section: Section::Common, serve: Serve::Native(transfer::pull) },
    Command { name: "push", aliases: &[], summary: "Upload an image to a registry", section: Section::Common, serve: Serve::Native(transfer::push) },
    Command { name: "images", aliases: &[], summary: "List images", section: Section::Common, serve: Serve::Native(images::run) },
    Command { name: "login", aliases: &[], summary: "Authenticate to a registry", section: Section::Common, serve: Serve::Native(login::login) },
    Command { name: "logout", aliases: &[], summary: "Log out from a registry", section: Section::Common, serve: Serve::Native(login::logout) },
    Command { name: "search", aliases: &[], summary: "Search Docker Hub for images", section: Section::Common, serve: Serve::Native(search::search) },
    Command { name: "version", aliases: &[], summary: "Show the Docker version information", section: Section::Common, serve: Serve::Native(version::run) },
    Command { name: "info", aliases: &[], summary: "Display system-wide information", section: Section::Common, serve: Serve::Native(info::run) },
    Command { name: "builder", aliases: &[], summary: "Manage builds", section: Section::Management, serve: Serve::Native(plugins::builder) },
    missing("checkpoint", Section::Management, "Manage checkpoints"),
    group("container", Section::Management, "Manage containers", CONTAINER),
    group("context", Section::Management, "Manage contexts", CONTEXT),
    group("image", Section::Management, "Manage images", IMAGE),
    group("manifest", Section::Management, "Manage Docker image manifests and manifest lists", manifest::COMMANDS),
    group("network", Section::Management, "Manage networks", NETWORK),
    missing("plugin", Section::Management, "Manage plugins"),
    group("system", Section::Management, "Manage Docker", SYSTEM),
    group("volume", Section::Management, "Manage volumes", VOLUME),
    missing("swarm", Section::Swarm, "Manage Swarm"),
    Command { name: "attach", aliases: &[], summary: "Attach local standard input, output, and error streams to a running container", section: Section::Other, serve: Serve::Native(commands::attach) },
    Command { name: "commit", aliases: &[], summary: "Create a new image from a container's changes", section: Section::Other, serve: Serve::Native(container_ops::commit) },
    Command { name: "cp", aliases: &[], summary: "Copy files/folders between a container and the local filesystem", section: Section::Other, serve: Serve::Native(commands::cp) },
    Command { name: "create", aliases: &[], summary: "Create a new container", section: Section::Other, serve: Serve::Native(commands::create) },
    Command { name: "diff", aliases: &[], summary: "Inspect changes to files or directories on a container's filesystem", section: Section::Other, serve: Serve::Native(container_ops::diff) },
    Command { name: "events", aliases: &[], summary: "Get real time events from the server", section: Section::Other, serve: Serve::Native(system::events) },
    Command { name: "export", aliases: &[], summary: "Export a container's filesystem as a tar archive", section: Section::Other, serve: Serve::Native(archive::export) },
    Command { name: "history", aliases: &[], summary: "Show the history of an image", section: Section::Other, serve: Serve::Native(image::history) },
    Command { name: "import", aliases: &[], summary: "Import the contents from a tarball to create a filesystem image", section: Section::Other, serve: Serve::Native(archive::import) },
    Command { name: "inspect", aliases: &[], summary: "Return low-level information on Docker objects", section: Section::Other, serve: Serve::Native(inspect::run) },
    Command { name: "kill", aliases: &[], summary: "Kill one or more running containers", section: Section::Other, serve: Serve::Native(commands::kill) },
    Command { name: "load", aliases: &[], summary: "Load an image from a tar archive or STDIN", section: Section::Other, serve: Serve::Native(archive::load) },
    Command { name: "logs", aliases: &[], summary: "Fetch the logs of a container", section: Section::Other, serve: Serve::Native(commands::logs) },
    Command { name: "pause", aliases: &[], summary: "Pause all processes within one or more containers", section: Section::Other, serve: Serve::Native(container_ops::pause) },
    Command { name: "port", aliases: &[], summary: "List port mappings or a specific mapping for the container", section: Section::Other, serve: Serve::Native(container_ops::port) },
    Command { name: "rename", aliases: &[], summary: "Rename a container", section: Section::Other, serve: Serve::Native(container_ops::rename) },
    Command { name: "restart", aliases: &[], summary: "Restart one or more containers", section: Section::Other, serve: Serve::Native(commands::restart) },
    Command { name: "rm", aliases: &[], summary: "Remove one or more containers", section: Section::Other, serve: Serve::Native(commands::rm) },
    Command { name: "rmi", aliases: &[], summary: "Remove one or more images", section: Section::Other, serve: Serve::Native(image::rmi) },
    Command { name: "save", aliases: &[], summary: "Save one or more images to a tar archive (streamed to STDOUT by default)", section: Section::Other, serve: Serve::Native(archive::save) },
    Command { name: "start", aliases: &[], summary: "Start one or more stopped containers", section: Section::Other, serve: Serve::Native(commands::start) },
    Command { name: "stats", aliases: &[], summary: "Display a live stream of container(s) resource usage statistics", section: Section::Other, serve: Serve::Native(commands::stats) },
    Command { name: "stop", aliases: &[], summary: "Stop one or more running containers", section: Section::Other, serve: Serve::Native(commands::stop) },
    Command { name: "tag", aliases: &[], summary: "Create a tag TARGET_IMAGE that refers to SOURCE_IMAGE", section: Section::Other, serve: Serve::Native(image::tag) },
    Command { name: "top", aliases: &[], summary: "Display the running processes of a container", section: Section::Other, serve: Serve::Native(container_ops::top) },
    Command { name: "unpause", aliases: &[], summary: "Unpause all processes within one or more containers", section: Section::Other, serve: Serve::Native(container_ops::unpause) },
    Command { name: "update", aliases: &[], summary: "Update configuration of one or more containers", section: Section::Other, serve: Serve::Native(container_ops::update) },
    Command { name: "wait", aliases: &[], summary: "Block until one or more containers stop, then print their exit codes", section: Section::Other, serve: Serve::Native(commands::wait) },
    Command { name: "bake", aliases: &[], summary: "Build from a file", section: Section::Hidden, serve: Serve::Native(plugins::bake) },
    missing("config", Section::Hidden, "Manage Swarm configs"),
    missing("node", Section::Hidden, "Manage Swarm nodes"),
    missing("secret", Section::Hidden, "Manage Swarm secrets"),
    missing("service", Section::Hidden, "Manage Swarm services"),
    missing("stack", Section::Hidden, "Manage Swarm stacks"),
];

/// Finds a command or one of its aliases.
pub fn find<'a>(commands: &'a [Command], name: &str) -> Option<&'a Command> {
    commands.iter().find(|c| c.name == name || c.aliases.contains(&name))
}

/// Ends the process on a panic of any of its threads, once the hook before
/// has printed it: the command would wait for a thread that is gone.
/// [`streams::enter_raw_mode`] adds its own hook, before or after this one.
fn end_on_panic() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        before(info);
        std::process::abort();
    }));
}

/// Runs `PROGRAM ARGS...`: `ctrs client`, whose `args` come after `client`,
/// or the plugins' entry point.
pub fn main(program: &str, args: &[String]) -> ExitCode {
    end_on_panic();
    let result = run(program, args, Environment::capture());
    finish(result)
}

/// The process exit for a command result: prints the failure message and
/// returns its status, or dies by its signal.
pub fn finish(result: Result<(), Failure>) -> ExitCode {
    let failure = match result {
        Ok(()) => return ExitCode::SUCCESS,
        Err(failure) => failure,
    };
    if !failure.message.is_empty() {
        let _ = writeln!(io::stderr(), "{}", failure.message);
    }
    match failure.exit {
        Exit::Code(code) | Exit::Abort(code) => ExitCode::from(code),
        Exit::Signal(signal) => {
            // SAFETY: `signal` is a valid signal number and SIG_DFL installs
            // no handler, so no code runs asynchronously.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
            // SAFETY: raising a signal with its default disposition touches
            // no memory of this process.
            unsafe { libc::raise(signal) };
            ExitCode::from(128u8.wrapping_add(signal as u8))
        }
    }
}

/// Runs one invocation as `program`, with `env` as its environment.
pub fn run(program: &str, args: &[String], env: Environment) -> Result<(), Failure> {
    let (globals, rest) = parse_globals(program, args)?;
    let level = match globals.log_level.as_deref().filter(|l| !l.is_empty()) {
        Some(text) => log::Level::parse(text).ok_or_else(|| Failure::general(format!("Unable to parse logging level: {text}")))?,
        None => log::Level::Info,
    };
    log::set_level(if globals.debug { log::Level::Debug } else { level });
    let config_dir = match &globals.config {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match env.get_os("DOCKER_CONFIG") {
            Some(dir) => PathBuf::from(dir),
            None => home_dir(&env).join(".docker"),
        },
    };
    let prefix: Vec<String> = args[..args.len() - rest.len()].iter().filter(|a| !matches!(a.as_str(), "--help" | "-h")).cloned().collect();
    let mut cli = Cli { program: program.to_owned(), argv: args.to_vec(), globals, env, config_dir, config: ConfigFile::default(), endpoint: None, api: None, invoked: None };
    cli.config = load_config(&mut cli)?;
    if cli.globals.help {
        return help_for(&mut cli, &prefix, &rest, HelpAsked::Flag);
    }
    let Some((name, args)) = rest.split_first() else {
        if cli.globals.version {
            let text = format!("{} version {}, build {}\n", cli.program, env!("CARGO_PKG_VERSION"), version::GIT_COMMIT);
            return cli.out(&text);
        }
        let text = top_help(&cli);
        return cli.err(&text);
    };
    if name == "help" {
        return help_for(&mut cli, &prefix, args, HelpAsked::Command);
    }
    let result = dispatch(&mut cli, COMMANDS, &[], name, args);
    hooks::after(&mut cli, result)
}

/// How help was asked for: `--help` before the command, or the `help`
/// command, which fails on a topic that is neither a command nor a plugin.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HelpAsked {
    Flag,
    Command,
}

fn dispatch(cli: &mut Cli, commands: &[Command], parents: &[&str], name: &str, args: &[String]) -> Result<(), Failure> {
    if parents.is_empty() {
        plugins::before_any_command(cli)?;
    }
    let path = command_path(&cli.program, parents);
    let Some(command) = find(commands, name) else {
        if parents.is_empty() {
            if let Some(result) = plugins::run_named(cli, name) {
                cli.invoked = Some(hooks::Invoked::Plugin { args: std::iter::once(name.to_owned()).chain(args.iter().cloned()).collect() });
                return result;
            }
            return Err(plugins::unknown_command(&cli.program, name));
        }
        let usage = if parents == ["manifest"] { format!("{path} COMMAND") } else { path.clone() };
        return Err(Failure::general(format!("{}: unknown command: {path} {name}\n\nUsage:  {usage}\n\nRun '{path} --help' for more information", cli.program)));
    };
    match command.serve {
        Serve::Native(handler) => handler(cli, args),
        Serve::Group(children) => {
            let mut nested = parents.to_vec();
            nested.push(command.name);
            match args.split_first() {
                None => {
                    let text = group_help(&cli.program, &nested, command);
                    let lead = if command.name == "manifest" { "\n" } else { "" };
                    cli.err(&format!("{lead}{text}"))
                }
                Some((first, _)) if first == "--help" || first == "-h" => {
                    let text = group_help(&cli.program, &nested, command);
                    cli.out(&text)
                }
                Some((first, rest)) => dispatch(cli, children, &nested, first, rest),
            }
        }
        Serve::Missing => Err(Failure::general(format!("{}: {path} {} is not implemented yet; it does not fall back to Docker", cli.program, command.name))),
    }
}

fn command_path(program: &str, parents: &[&str]) -> String {
    let mut path = program.to_owned();
    for p in parents {
        path.push(' ');
        path.push_str(p);
    }
    path
}

fn help_for(cli: &mut Cli, prefix: &[String], topic: &[String], asked: HelpAsked) -> Result<(), Failure> {
    let mut commands = COMMANDS;
    let mut parents: Vec<&str> = Vec::new();
    let mut found: Option<&Command> = None;
    for word in topic {
        let Some(command) = find(commands, word) else {
            if found.is_none()
                && let Some(result) = plugins::run_named(cli, word)
            {
                return result;
            }
            if asked == HelpAsked::Flag {
                let text = top_help(cli);
                return cli.out(&text);
            }
            return Err(Failure::general(format!("unknown help topic: {}", topic.join(" "))));
        };
        if let Some(previous) = found {
            parents.push(previous.name);
        }
        found = Some(command);
        match command.serve {
            Serve::Group(children) => commands = children,
            Serve::Native(_) | Serve::Missing => commands = &[],
        }
    }
    let text = match found {
        None => top_help(cli),
        Some(command) => match command.serve {
            Serve::Group(_) => {
                parents.push(command.name);
                group_help(&cli.program, &parents, command)
            }
            Serve::Native(handler) => {
                let mut argv = prefix.to_vec();
                argv.extend(parents.iter().map(|p| (*p).to_owned()));
                argv.push(command.name.to_owned());
                argv.push("--help".to_owned());
                cli.argv = argv;
                let args = vec!["--help".to_owned()];
                return handler(cli, &args);
            }
            Serve::Missing => format!("{} {} is not implemented yet; it does not fall back to Docker.\n", command_path(&cli.program, &parents), command.name),
        },
    };
    cli.out(&text)
}

/// The top-level help: this client's own layout, with the plugin stubs
/// Docker's `AddPluginCommandStubs` adds to its root command, decorated and
/// padded as its usage template pads them: to the longest name of any root
/// command, plugins included, and at least cobra's 11.
fn top_help(cli: &Cli) -> String {
    let program = &cli.program;
    let broken = if cli.debug_enabled() { plugins::BrokenLinks::Keep } else { plugins::BrokenLinks::Skip };
    let listed = plugins::list(&cli.config.plugins, broken);
    let padding = COMMANDS.iter().map(|c| c.name.len()).chain(listed.iter().map(|p| p.name.len())).max().unwrap_or(0).max(11);
    let mut out = format!("Usage:  {program} [OPTIONS] COMMAND\n\nA Docker-compatible client for the Docker Engine API; it never runs Docker.\n");
    let mut native: Vec<(String, &str)> = Vec::new();
    let mut missing = Vec::new();
    for command in COMMANDS.iter().filter(|c| c.section != Section::Hidden) {
        match command.serve {
            Serve::Native(_) | Serve::Group(_) if has_native(command) => native.push((format!("{} ", command.name), command.summary)),
            Serve::Native(_) | Serve::Group(_) | Serve::Missing => missing.push(command.name),
        }
    }
    native.extend(listed.iter().filter(|p| p.error.is_none() && !p.metadata.hidden).map(|p| (format!("{}*", p.name), p.metadata.short_description.as_str())));
    native.sort_by(|a, b| a.0[..a.0.len() - 1].cmp(&b.0[..b.0.len() - 1]));
    out.push_str("\nCommands:\n");
    for (name, summary) in native {
        out.push_str(&format!("  {name:<width$}{summary}\n", width = padding + 1));
    }
    out.push_str("\nNot implemented yet (they fail; nothing falls back to Docker):\n");
    out.push_str(&wrap(&missing.join(", "), 2, 78));
    let invalid: Vec<&plugins::Plugin> = listed.iter().filter(|p| p.error.is_some()).collect();
    if !invalid.is_empty() {
        out.push_str("\nInvalid Plugins:\n");
        for p in invalid {
            out.push_str(&format!("  {:<padding$} {}\n", p.name, p.error.as_deref().unwrap_or_default()));
        }
    }
    out.push_str(concat!(
        "\nGlobal Options:\n",
        "      --config string      Location of client config files (default\n",
        "                           DOCKER_CONFIG, else ~/.docker)\n",
        "  -c, --context string     Name of the context to use to connect to the\n",
        "                           daemon (overrides DOCKER_HOST env var)\n",
        "  -D, --debug              Enable debug mode\n",
        "  -H, --host string        Daemon socket to connect to (default: the\n",
        "                           ctrs engine's socket)\n",
        "  -l, --log-level string   Set the logging level (\"debug\", \"info\",\n",
        "                           \"warn\", \"error\", \"fatal\") (default \"info\")\n",
        "      --tls                Use TLS; implied by --tlsverify\n",
        "      --tlscacert string   Trust certs signed only by this CA\n",
        "      --tlscert string     Path to TLS certificate file\n",
        "      --tlskey string      Path to TLS key file\n",
        "      --tlsverify          Use TLS and verify the remote\n",
        "  -v, --version            Print version information and quit\n",
    ));
    out.push_str(&format!("\nRun '{program} COMMAND --help' for more information on a command.\n\nExamples:\n  {program} version\n  {program} ps --all\n\nSee ctrs --help for ctrs's own commands.\n"));
    out
}

fn has_native(command: &Command) -> bool {
    match command.serve {
        Serve::Native(_) => true,
        Serve::Group(children) => children.iter().any(has_native),
        Serve::Missing => false,
    }
}

fn group_help(program: &str, path: &[&str], command: &Command) -> String {
    let path = command_path(program, path);
    if command.name == "manifest" {
        return manifest::group_usage(&path);
    }
    let mut out = format!("Usage:  {path} COMMAND\n\n{}\n\nCommands:\n", command.summary);
    let Serve::Group(children) = command.serve else { return out };
    let mut missing = Vec::new();
    for child in children.iter().filter(|c| c.section != Section::Hidden) {
        if has_native(child) {
            out.push_str(&format!("  {:<11} {}\n", child.name, child.summary));
        } else {
            missing.push(child.name);
        }
    }
    if !missing.is_empty() {
        out.push_str("\nNot implemented yet (they fail; nothing falls back to Docker):\n");
        out.push_str(&wrap(&missing.join(", "), 2, 78));
    }
    out.push_str(&format!("\nRun '{path} COMMAND --help' for more information on a command.\n"));
    out
}

fn wrap(text: &str, indent: usize, width: usize) -> String {
    let mut out = String::new();
    let mut line = " ".repeat(indent);
    for word in text.split(' ') {
        if line.len() > indent && line.len() + 1 + word.len() > width {
            out.push_str(line.trim_end());
            out.push('\n');
            line = " ".repeat(indent);
        }
        if line.len() > indent {
            line.push(' ');
        }
        line.push_str(word);
    }
    out.push_str(line.trim_end());
    out.push('\n');
    out
}

fn home_dir(env: &Environment) -> PathBuf {
    env.get_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Reads `config.json`; a malformed file warns on stderr, as Docker does,
/// and leaves the defaults.
fn load_config(cli: &mut Cli) -> Result<ConfigFile, Failure> {
    let path = cli.config_dir.join("config.json");
    let empty = ConfigFile { plugins: plugins::Config { dir: cli.config_dir.clone(), ..plugins::Config::default() }, ..ConfigFile::default() };
    let warn = |cli: &mut Cli, error: &str| cli.err(&format!("WARNING: Error parsing config file ({}): {error}\n", path.display()));
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(empty),
        Err(e) => {
            let text = format!("WARNING: Error loading config file: open {}: {}\n", path.display(), errno_text(&e));
            cli.err(&text)?;
            return Ok(empty);
        }
    };
    let mut bytes = Vec::new();
    if let Err(e) = io::Read::read_to_end(&mut file, &mut bytes) {
        warn(cli, &format!("read {}: {}", path.display(), errno_text(&e)))?;
        return Ok(empty);
    }
    let mut mistyped = false;
    let value = match value::decode_members(&bytes) {
        Ok((value::Value::Map(entries), _)) => {
            let decoded = configfile::decode(&entries);
            match configfile::type_error(&entries) {
                Some(error) => {
                    mistyped = true;
                    warn(cli, &error)?;
                }
                None => {
                    if let Some(error) = auth::undecodable(&decoded) {
                        warn(cli, &error)?;
                    }
                }
            }
            serde_json::from_str::<serde_json::Value>(&value::Value::Map(decoded).to_json()).expect("a decoded config.json is JSON")
        }
        Ok((value::Value::Nil, _)) | Err(value::DecodeError::Eof) => return Ok(empty),
        Ok((other, _)) => {
            warn(cli, &format!("json: cannot unmarshal {} into Go value of type configfile.ConfigFile", other.json_kind()))?;
            return Ok(empty);
        }
        Err(e) => {
            warn(cli, &e.text())?;
            return Ok(empty);
        }
    };
    let text = |key: &str| value.get(key).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let index = value.get("auths").and_then(|a| a.get("https://index.docker.io/v1/"));
    let field = |key: &str| index.and_then(|i| i.get(key)).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty());
    let index_username = match field("auth") {
        Some(auth) if !mistyped => auth::decode_auth(auth).map(|(user, _)| user),
        Some(_) | None => field("username").map(str::to_owned),
    };
    let plugins = match plugins::Config::from_value(cli.config_dir.clone(), &value) {
        Ok(plugins) => plugins,
        Err(e) => {
            let text = format!("WARNING: Error loading config file: {}: {e}\n", path.display());
            cli.err(&text)?;
            empty.plugins.clone()
        }
    };
    let http_headers = match value.get("HttpHeaders") {
        Some(serde_json::Value::Object(map)) => map.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect(),
        _ => Vec::new(),
    };
    Ok(ConfigFile { ps_format: text("psFormat"), images_format: text("imagesFormat"), index_username: index_username.filter(|u| !u.is_empty()), plugins, http_headers, current_context: text("currentContext"), document: value })
}

/// `DOCKER_CUSTOM_HEADERS`: comma-separated `key=value` pairs, which
/// replace `HttpHeaders`. Quoted CSV fields are not read.
fn custom_headers(value: &str) -> Result<Vec<(String, String)>, String> {
    const VAR: &str = "DOCKER_CUSTOM_HEADERS";
    if value.contains('"') {
        return Err(format!("failed to parse custom headers from {VAR} environment variable: value must be formatted as comma-separated key=value pairs"));
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for kv in value.split(',') {
        let Some((k, v)) = kv.split_once('=') else {
            return Err(format!("failed to set custom headers from {VAR} environment variable: missing \"=\" in key=value pair: '{kv}'"));
        };
        let k = k.trim();
        if k.is_empty() {
            return Err(format!("failed to set custom headers from {VAR} environment variable: value contains a key=value pair with an empty key: '{kv}'"));
        }
        let key = api::canonical_header(k);
        match out.iter_mut().find(|(name, _)| *name == key) {
            Some(entry) => entry.1 = v.to_owned(),
            None => out.push((key, v.to_owned())),
        }
    }
    Ok(out)
}

/// An OS error as Go prints it: the lowercase `strerror` text, without
/// Rust's `(os error N)` suffix.
pub fn errno_text(e: &io::Error) -> String {
    let text = e.to_string();
    let text = match text.find(" (os error ") {
        Some(at) => text[..at].to_owned(),
        None => text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// The command would go on without its thread, and wait for it: in a
    /// `docker attach`, with a raw terminal.
    #[test]
    fn a_panic_of_a_thread_ends_the_client_and_puts_the_terminal_back() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        const PART: &str = "CTRS_TEST_CLIENT_PANIC";
        let raw = || streams::enter_raw_mode(streams::STDIN, &Environment::default()).unwrap();
        match std::env::var(PART).as_deref() {
            Ok(order) => {
                if order == "raw first" { raw() }
                end_on_panic();
                if order != "raw first" { raw() }
                let _ = std::thread::spawn(|| panic!("in a thread")).join();
                return;
            }
            Err(_) => {}
        }
        for order in ["raw first", "raw last"] {
            let (mut ours, mut theirs) = (0, 0);
            // SAFETY: openpty writes two descriptors, which nothing else owns.
            let (_ours, theirs) = unsafe {
                assert_eq!(libc::openpty(&mut ours, &mut theirs, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
                (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
            };
            let flags = || {
                // SAFETY: tcgetattr writes one termios into the struct it is given.
                unsafe {
                    let mut state: libc::termios = std::mem::zeroed();
                    assert_eq!(libc::tcgetattr(theirs.as_raw_fd(), &mut state), 0);
                    // A Mac's kernel sets PENDIN itself as line editing comes
                    // back, until the next read.
                    (state.c_iflag, state.c_oflag, state.c_cflag, state.c_lflag & !libc::PENDIN)
                }
            };
            let before = flags();
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["docker_client::tests::a_panic_of_a_thread_ends_the_client_and_puts_the_terminal_back", "--exact"])
                .env(PART, order)
                .stdin(theirs.try_clone().unwrap())
                .output()
                .unwrap();
            assert_eq!(std::os::unix::process::ExitStatusExt::signal(&ended.status), Some(libc::SIGABRT), "{order}: {ended:?}");
            assert_eq!(flags(), before, "{order}");
        }
    }

    #[test]
    fn globals_stop_at_the_command_and_keep_its_arguments() {
        let (globals, rest) = parse_globals("ctrs client", &args(&["-D", "-H", "unix:///a.sock", "--context=", "run", "alpine", "--help", "--", "-H"])).unwrap();
        assert!(globals.debug && !globals.help);
        assert_eq!(globals.host.as_deref(), Some("unix:///a.sock"));
        assert_eq!(globals.context, None);
        assert_eq!(rest, args(&["run", "alpine", "--help", "--", "-H"]));
        let (_, rest) = parse_globals("ctrs client", &args(&["--", "ps", "--help"])).unwrap();
        assert_eq!(rest, args(&["ps", "--help"]));
    }

    #[test]
    fn global_errors_are_usage_errors() {
        let e = parse_globals("ctrs client", &args(&["--bogus"])).unwrap_err();
        assert_eq!(e, Failure::new(125, "unknown flag: --bogus\n\nUsage:  ctrs client [OPTIONS] COMMAND [ARG...]\n\nRun 'ctrs client --help' for more information"));
        let e = parse_globals("ctrs client", &args(&["-H", "unix:///a", "-H", "unix:///b", "ps"])).unwrap_err();
        assert!(e.message.starts_with("invalid argument \"unix:///b\" for \"-H, --host\" flag: specify only one -H\n\nUsage:"), "{e:?}");
    }

    #[test]
    fn every_docker_command_has_one_entry() {
        let mut names = std::collections::HashSet::new();
        for command in COMMANDS {
            assert!(names.insert(command.name), "{} is listed twice", command.name);
        }
        assert!(find(COMMANDS, "ps").is_some() && find(COMMANDS, "compose").is_none());
    }
}
