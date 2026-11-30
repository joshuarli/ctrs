//! The container and stream commands of Docker CLI 29.10.0:
//! `create`, `run`, `start`, `stop`, `restart`, `kill`, `wait`, `rm`, `exec`,
//! `attach`, `logs`, `stats` and `cp`, each also under `container`. Each
//! module names the oracle source it follows.

mod attach;
pub(crate) mod copts;
mod cp;
mod exec;
mod inflate;
pub mod help;
mod lifecycle;
mod logs;
mod run;
mod stats;
pub mod tar;

pub use attach::attach;
pub use attach::container_attach;
pub use cp::container_cp;
pub use cp::cp;
pub use exec::container_exec;
pub use exec::exec;
pub use lifecycle::container_kill;
pub use lifecycle::container_restart;
pub use lifecycle::container_rm;
pub use lifecycle::container_start;
pub use lifecycle::container_stop;
pub use lifecycle::container_wait;
pub use lifecycle::kill;
pub use lifecycle::restart;
pub use lifecycle::rm;
pub use lifecycle::start;
pub use lifecycle::stop;
pub use lifecycle::wait;
pub use logs::container_logs;
pub use logs::logs;
pub use run::container_create;
pub use run::container_run;
pub use run::create;
pub use run::run;
pub use stats::container_stats;
pub use stats::stats;

use super::api::Api;
use super::api::ApiError;
use super::flags::Parsed;
use super::Cli;
use super::Failure;

/// The two grammars of a command Docker also lists under a management
/// command: `stop …` and `container stop …`.
macro_rules! specs {
    ($top:ident, $nested:ident, $group:literal, $name:literal, $rest:literal, $help:expr, $flags:expr, $arity:expr, $interspersed:expr, $older:expr) => {
        const $top: $crate::docker_client::CommandSpec =
            $crate::docker_client::CommandSpec { path: $name, usage: concat!($name, " ", $rest), help: $help, flags: $flags, arity: $arity, interspersed: $interspersed, older_help: $older };
        const $nested: $crate::docker_client::CommandSpec = $crate::docker_client::CommandSpec {
            path: concat!($group, " ", $name),
            usage: concat!($group, " ", $name, " ", $rest),
            help: $help,
            flags: $flags,
            arity: $arity,
            interspersed: $interspersed,
            older_help: $older,
        };
    };
}
pub(crate) use specs;

/// Docker's `withHelp`: `PROGRAM: ERROR` and a pointer to the command's help.
pub fn with_help(cli: &Cli, command: &str, message: &str) -> String {
    format!("{program}: {message}\n\nRun '{program} {command} --help' for more information", program = cli.program)
}

/// Docker's `toStatusError` for `run`: 127 when the error says the
/// executable is missing, 126 when it may not be run, else 125.
pub fn status_error(cli: &Cli, command: &str, message: &str) -> Failure {
    let code = if message.contains("executable file not found") || message.contains("no such file or directory") || message.contains("system cannot find the file specified") {
        127
    } else if message.contains("permission denied") || message.contains("is a directory") {
        126
    } else {
        125
    };
    Failure::new(code, with_help(cli, command, message))
}

/// Go's `errors.Join` of the failures, one per line, as status 1.
pub fn joined(errors: Vec<String>) -> Result<(), Failure> {
    if errors.is_empty() {
        return Ok(());
    }
    Err(Failure::general(errors.join("\n")))
}

/// What a flag needs from the engine, as Docker's flag annotations state.
#[derive(Clone, Copy, Debug)]
pub enum Needs {
    /// An API version at least this.
    Version(&'static str),
    /// An engine on this OS.
    OsType(&'static str),
    /// An engine with experimental features.
    Experimental,
}

/// Docker's `areFlagsSupported`: every given flag the engine cannot take
/// fails, together, before the command runs.
pub fn check_supported(cli: &mut Cli, parsed: &Parsed, needs: &[(&str, Needs)]) -> Result<(), Failure> {
    let given: Vec<&(&str, Needs)> = needs.iter().filter(|(flag, _)| parsed.is_set(flag)).collect();
    if given.is_empty() {
        return Ok(());
    }
    let api = cli.api()?;
    let ping = api.ping().cloned().unwrap_or_default();
    let version = api.version().to_owned();
    let mut errors = Vec::new();
    for (flag, need) in given {
        match need {
            Needs::Version(min) if super::api::version_less(&version, min) => errors.push(format!("\"--{flag}\" requires API version {min}, but the Docker daemon API version is {version}")),
            Needs::OsType(os) if ping.os_type.as_deref().is_some_and(|t| t != *os) => {
                errors.push(format!("\"--{flag}\" is only supported on a Docker daemon running on {os}, but the Docker daemon is running on {}", ping.os_type.as_deref().unwrap_or("")))
            }
            Needs::Experimental if !ping.experimental => errors.push(format!("\"--{flag}\" is only supported on a Docker daemon with experimental features enabled")),
            Needs::Version(_) | Needs::OsType(_) | Needs::Experimental => {}
        }
    }
    joined(errors)
}

/// Runs `op` for each container, at most 50 at once, each on its own
/// connection, as Docker's `parallelOperation` does; the results come back
/// in argument order.
pub fn parallel(cli: &mut Cli, ids: &[String], op: impl Fn(&mut Api, &str) -> Result<(), ApiError> + Sync) -> Result<Vec<Result<(), ApiError>>, Failure> {
    let api = cli.api()?.clone();
    let mut results = Vec::with_capacity(ids.len());
    for batch in ids.chunks(50) {
        let done: Vec<Result<(), ApiError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|id| {
                    let mut api = api.clone();
                    let op = &op;
                    scope.spawn(move || op(&mut api, id))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(ApiError::Protocol("the request thread panicked".to_owned())))).collect()
        });
        results.extend(done);
    }
    Ok(results)
}

/// moby's `trimID`: the ID or name without surrounding space.
/// The detach keys a command uses: its `--detach-keys`, else
/// `config.json`'s `detachKeys`.
pub fn detach_keys(cli: &Cli, flag: &str) -> String {
    if !flag.is_empty() {
        return flag.to_owned();
    }
    cli.config.document.get("detachKeys").and_then(serde_json::Value::as_str).unwrap_or("").to_owned()
}

pub fn trim_id(kind: &str, id: &str) -> Result<String, ApiError> {
    let id = id.trim();
    if id.is_empty() {
        return Err(ApiError::Protocol(format!("invalid {kind} name or ID: value is empty")));
    }
    Ok(id.to_owned())
}

/// A JSON body for a request.
pub fn json_body(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// A container's inspect document, as `ContainerInspect` returns it.
pub fn inspect(api: &mut Api, id: &str) -> Result<serde_json::Value, ApiError> {
    let id = trim_id("container", id)?;
    let body = api.get_body(&format!("/containers/{id}/json"), &super::api::Query::new(), 64 << 20)?;
    super::value::decode_serde(&body).map_err(ApiError::Protocol)
}

/// A boolean at `path` in a JSON document; absent is false.
pub fn flag_at(value: &serde_json::Value, path: &[&str]) -> bool {
    let mut v = value;
    for key in path {
        match v.get(key) {
            Some(next) => v = next,
            None => return false,
        }
    }
    v.as_bool().unwrap_or(false)
}

/// Docker's `cidFile`: the container ID written to `--cidfile`, which must
/// not exist yet, and removed again when no ID was written.
#[derive(Debug)]
pub struct CidFile {
    path: Option<std::path::PathBuf>,
    written: bool,
}

impl CidFile {
    pub fn create(path: &str) -> Result<CidFile, String> {
        if path.is_empty() {
            return Ok(CidFile { path: None, written: false });
        }
        let p = std::path::PathBuf::from(path);
        if std::fs::metadata(&p).is_ok() {
            return Err(format!("container ID file found, make sure the other container isn't running or delete {path}"));
        }
        std::fs::File::create(&p).map_err(|e| format!("failed to create the container ID file: open {path}: {}", super::errno_text(&e)))?;
        Ok(CidFile { path: Some(p), written: false })
    }

    pub fn write(&mut self, id: &str) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        std::fs::write(path, id).map_err(|e| format!("failed to write the container ID ({id}) to file: {}", super::errno_text(&e)))?;
        self.written = true;
        Ok(())
    }
}

impl Drop for CidFile {
    fn drop(&mut self) {
        if let Some(path) = &self.path
            && !self.written
        {
            let _ = std::fs::remove_file(path);
        }
    }
}
