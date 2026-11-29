//! `create` and `run`: Docker's `cli/command/container/{create,run}.go`, the
//! image pull they make for a missing image (`pull`'s own, with its
//! credentials and progress on stderr), and the attach, wait and start
//! sequence of `runContainer`.

use std::sync::mpsc;

use serde_json::json;
use serde_json::Value;

use super::super::api::ApiError;
use super::super::api::Query;
use super::super::flags::Parsed;
use super::super::flags::Spec;
use super::super::opts;
use super::super::opts::Out;
use super::super::reference;
use super::super::reference::Named;
use super::super::streams;
use super::super::streams::Attached;
use super::super::streams::Ended;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::transfer;
use super::super::transfer::Tags;
use super::super::transport::RequestBody;
use super::super::value::decode_serde;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::copts;
use super::help;
use super::lifecycle;
use super::lifecycle::ExitWait;
use super::specs;
use super::CidFile;
use super::Needs;

/// `run`'s own flags, then those it shares with `create`.
const RUN_ONLY: &[Spec] = &[Spec::bool("detach", Some('d')), Spec::value("detach-keys", None, "string"), Spec::bool("sig-proxy", None)];

static RUN_FLAGS: std::sync::LazyLock<Vec<Spec>> = std::sync::LazyLock::new(|| RUN_ONLY.iter().chain(copts::COMMON).copied().collect());

fn run_flags() -> &'static [Spec] {
    &RUN_FLAGS
}

const CREATE_FLAGS: &[Spec] = copts::COMMON;

specs!(CREATE, CONTAINER_CREATE, "container", "create", "[OPTIONS] IMAGE [COMMAND] [ARG...]", help::CREATE, CREATE_FLAGS, Arity::AtLeast(1), false, Some(("1.56", help::CREATE_BEFORE_1_56)));

const NEEDS: &[(&str, Needs)] = &[
    ("platform", Needs::Version("1.32")),
    ("stop-timeout", Needs::Version("1.25")),
    ("cgroupns", Needs::Version("1.41")),
    ("gpus", Needs::Version("1.40")),
    ("health-start-period", Needs::Version("1.29")),
    ("health-start-interval", Needs::Version("1.44")),
    ("cpu-rt-period", Needs::Version("1.25")),
    ("cpu-rt-runtime", Needs::Version("1.25")),
    ("cpus", Needs::Version("1.25")),
    ("init", Needs::Version("1.25")),
    ("annotation", Needs::Version("1.43")),
    ("umask", Needs::Version("1.56")),
    ("umask", Needs::OsType("linux")),
    ("cpu-count", Needs::OsType("windows")),
    ("cpu-percent", Needs::OsType("windows")),
    ("io-maxbandwidth", Needs::OsType("windows")),
    ("io-maxiops", Needs::OsType("windows")),
];

pub fn create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_create(cli, &CREATE, args)
}

pub fn container_create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_create(cli, &CONTAINER_CREATE, args)
}

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = super::super::CommandSpec { path: "run", usage: "run [OPTIONS] IMAGE [COMMAND] [ARG...]", help: help::RUN, flags: run_flags(), arity: Arity::AtLeast(1), interspersed: false, older_help: Some(("1.56", help::RUN_BEFORE_1_56)) };
    run_run(cli, &spec, args)
}

pub fn container_run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = super::super::CommandSpec {
        path: "container run",
        usage: "container run [OPTIONS] IMAGE [COMMAND] [ARG...]",
        help: help::RUN,
        flags: run_flags(),
        arity: Arity::AtLeast(1),
        interspersed: false,
        older_help: Some(("1.56", help::RUN_BEFORE_1_56)),
    };
    run_run(cli, &spec, args)
}

/// When `create` and `run` pull: `--pull`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pull {
    Always,
    Missing,
    Never,
}

fn pull_option(cli: &Cli, command: &str, value: &str) -> Result<Pull, Failure> {
    match value {
        "always" => Ok(Pull::Always),
        "missing" | "" => Ok(Pull::Missing),
        "never" => Ok(Pull::Never),
        other => Err(Failure::new(125, super::with_help(cli, command, &format!("invalid pull option: '{other}': must be one of \"always\", \"missing\" or \"never\"")))),
    }
}

/// The parts of `config.json` these commands read that the client's
/// configuration does not keep: `detachKeys` and `proxies`.
fn client_config(cli: &Cli) -> Value {
    std::fs::read(cli.config_dir.join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

/// `ParseProxyConfig`: the configured proxies, for the engine's host or
/// `default`, as environment variables the `-e` values do not set.
fn proxy_env(cli: &mut Cli, env: Vec<String>) -> Result<Vec<String>, Failure> {
    let config = client_config(cli);
    let host = cli.endpoint()?.host.clone();
    let proxies = config.get("proxies").cloned().unwrap_or(Value::Null);
    let chosen = proxies.get(&host).or_else(|| proxies.get("default")).cloned().unwrap_or(Value::Null);
    let mut keys: Vec<(String, Option<String>)> = Vec::new();
    for e in env {
        let (k, v) = match e.split_once('=') {
            Some((k, v)) => (k.to_owned(), Some(v.to_owned())),
            None => (e.clone(), None),
        };
        match keys.iter_mut().find(|(key, _)| *key == k) {
            Some(slot) => slot.1 = v,
            None => keys.push((k, v)),
        }
    }
    for (var, field) in [("HTTP_PROXY", "httpProxy"), ("HTTPS_PROXY", "httpsProxy"), ("NO_PROXY", "noProxy"), ("FTP_PROXY", "ftpProxy"), ("ALL_PROXY", "allProxy")] {
        let Some(value) = chosen.get(field).and_then(Value::as_str).filter(|v| !v.is_empty()) else { continue };
        for name in [var.to_owned(), var.to_ascii_lowercase()] {
            if !keys.iter().any(|(k, _)| *k == name) {
                keys.push((name, Some(value.to_owned())));
            }
        }
    }
    Ok(keys.into_iter().map(|(k, v)| v.map_or(k.clone(), |v| format!("{k}={v}"))).collect())
}

/// What `runCreate` and `runRun` share: the checks, the engine's OS and the
/// parsed container.
fn prepare(cli: &mut Cli, parsed: &mut Parsed, command: &str) -> Result<(copts::Container, Pull), Failure> {
    let pull = pull_option(cli, command, parsed.last("pull").unwrap_or("missing"))?;
    for flag in copts::REFUSED {
        if parsed.is_set(flag) {
            return Err(Failure::new(125, format!("{}: {} --{flag} is refused: it bind-mounts the engine host's /var/run/docker.sock, which on a ctrs engine is another engine's socket, and copies every stored credential into the container; it does not fall back to Docker", cli.program, command)));
        }
    }
    let lifecycle_note = |cli: &mut Cli, flag: &str, note: &str| lifecycle::deprecated(cli, parsed, flag, note);
    lifecycle_note(cli, "kernel-memory", "and no longer supported by the kernel")?;
    lifecycle_note(cli, "disable-content-trust", "support for docker content trust was removed")?;
    super::check_supported(cli, parsed, NEEDS)?;
    let env: Vec<String> = parsed.all("env").iter().map(|e| (*e).to_owned()).collect();
    let env = proxy_env(cli, env)?;
    parsed.flags.retain(|(name, _)| *name != "env");
    let expanded: Vec<(&'static str, String)> = env.into_iter().map(|e| ("env", e)).collect();
    parsed.flags.extend(expanded);
    let ping = cli.api()?.ping().cloned();
    if ping.is_none() {
        cli.api()?.request("GET", "/_ping", &Query::new(), RequestBody::Empty)?;
    }
    let os_type = ping.and_then(|p| p.os_type).unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_default();
    let container = copts::parse(parsed, &cli.env, &os_type, &cwd).map_err(|e| Failure::new(125, super::with_help(cli, command, &e)))?;
    Ok((container, pull))
}

fn run_create(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(mut parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let (container, pull) = prepare(cli, &mut parsed, "create")?;
    let id = create_container(cli, &parsed, &container, pull)?;
    cli.out(&format!("{id}\n"))
}

/// `createContainer`: creates, pulling first for `--pull always`, or after
/// a missing image for `--pull missing`; prints the engine's warnings and
/// writes `--cidfile`.
fn create_container(cli: &mut Cli, parsed: &Parsed, container: &copts::Container, pull: Pull) -> Result<String, Failure> {
    let platform = opts::platform_flag(cli, parsed).map_err(Failure::general)?;
    let mut cid = CidFile::create(parsed.last("cidfile").unwrap_or("")).map_err(Failure::general)?;
    let image = parsed.args[0].clone();
    let named = reference::parse_any(&image).map_err(Failure::general)?;
    let quiet = parsed.bool("quiet");
    let progress = if quiet { Out::Discard } else { Out::Stderr };
    let pull_image = |cli: &mut Cli| {
        let named = Named::parse(&image).map_err(Failure::general)?;
        transfer::pull_image(cli, &named, Tags::One, platform.as_ref(), &progress)
    };
    if pull == Pull::Always {
        pull_image(cli)?;
    }
    let mut body = json!(container.config);
    let mut host = container.host_config.clone();
    let (rows, cols) = streams::STDOUT.size();
    host.insert("ConsoleSize".to_owned(), json!([rows, cols]));
    body["HostConfig"] = Value::Object(host);
    body["NetworkingConfig"] = container.networking.clone();
    let bytes = super::json_body(&body);
    let mut query = Query::new();
    if let Some(name) = parsed.last("name").filter(|n| !n.is_empty()) {
        query.push("name", name);
    }
    if let Some(p) = &platform {
        query.push("platform", p.path());
    }
    let send = |cli: &mut Cli| cli.api().map_err(|f| (false, f))?.request("POST", "/containers/create", &query, RequestBody::Bytes { content_type: "application/json", data: &bytes }).map_err(|e| (e.is_not_found(), Failure::from(e)));
    let mut response = match send(cli) {
        Ok(r) => r,
        Err((true, _)) if pull == Pull::Missing && let Some(named) = &named => {
            if !quiet {
                cli.err(&format!("Unable to find image '{}' locally\n", named.clone().tag_name_only().familiar_string()))?;
            }
            pull_image(cli)?;
            send(cli).map_err(|(_, f)| f)?
        }
        Err((_, f)) => return Err(f),
    };
    let created: Value = decode_serde(&response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?).map_err(Failure::general)?;
    for warning in created.get("Warnings").and_then(Value::as_array).into_iter().flatten() {
        cli.err(&format!("WARNING: {}\n", warning.as_str().unwrap_or("")))?;
    }
    let id = created.get("Id").and_then(Value::as_str).unwrap_or("").to_owned();
    cid.write(&id).map_err(Failure::general)?;
    Ok(id)
}

fn run_run(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(mut parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let mut signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let (mut container, pull) = prepare(cli, &mut parsed, "run")?;
    let detach = parsed.bool("detach");
    let sig_proxy = parsed.last("sig-proxy").is_none_or(|v| v == "true");
    if !detach {
        super::attach::check_tty(container.attach_stdin, container.tty)?;
    } else {
        if container.attach_given {
            return Err(Failure::general("conflicting options: cannot specify both --attach and --detach"));
        }
        container.attach_stdin = false;
        container.attach_stdout = false;
        container.attach_stderr = false;
        for key in ["AttachStdin", "AttachStdout", "AttachStderr", "StdinOnce"] {
            container.config.insert(key.to_owned(), json!(false));
        }
    }
    let flag_keys = parsed.last("detach-keys").unwrap_or("").to_owned();
    let detach_keys = if flag_keys.is_empty() { client_config(cli).get("detachKeys").and_then(Value::as_str).unwrap_or("").to_owned() } else { flag_keys.clone() };
    streams::validate_detach_keys(&flag_keys)?;
    let id = create_container(cli, &parsed, &container, pull).map_err(|f| if f.message.is_empty() { f } else { super::status_error(cli, "run", &f.message) })?;
    signals.set_on_terminate(OnTerminate::Note);
    if sig_proxy {
        let api = cli.api()?.clone();
        signals.forward_to(&api, &id)?;
    }
    let attach = container.attach_stdin || container.attach_stdout || container.attach_stderr;
    let tty = container.tty;
    if !attach {
        cli.out(&format!("{id}\n"))?;
        let status = ExitWait::send(cli.api()?, &id, container.auto_remove);
        if let Err(e) = start(cli, &id) {
            if container.auto_remove {
                status.status();
            }
            return Err(super::status_error(cli, "run", e.message()));
        }
        return Ok(());
    }
    let attached = Attached {
        stdin: container.attach_stdin,
        stdout: container.attach_stdout,
        stderr: container.attach_stderr.then_some(if tty { streams::STDOUT } else { streams::STDERR }),
        tty,
        detach_keys,
    };
    let conn = lifecycle::attach_request(cli.api()?, &id, &attached, false)?;
    let stream_socket = conn.socket().try_clone().map_err(|e| Failure::general(super::super::errno_text(&e)))?;
    let env = cli.env.clone();
    let status = ExitWait::send(cli.api()?, &id, container.auto_remove);
    let wait_socket = status.canceller();
    let stop = |socket: &Option<std::os::unix::net::UnixStream>| {
        if let Some(s) = socket {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    };
    enum Done {
        Stream(Result<Ended, Failure>),
        Status(Result<i64, String>),
    }
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(2);
        let stream_tx = tx.clone();
        let attached = &attached;
        let env = &env;
        let streamer = scope.spawn(move || {
            let _ = stream_tx.send(Done::Stream(streams::stream(conn, attached, env)));
        });
        if let Err(e) = start(cli, &id) {
            let _ = stream_socket.shutdown(std::net::Shutdown::Both);
            let _ = streamer.join();
            if container.auto_remove {
                status.status();
            } else {
                stop(&wait_socket);
            }
            return Err(super::status_error(cli, "run", e.message()));
        }
        scope.spawn(move || {
            let _ = tx.send(Done::Status(status.outcome()));
        });
        if tty && streams::STDOUT.is_terminal() {
            let api = cli.api()?.clone();
            signals.monitor_size(&api, &id, false)?;
        }
        let first = rx.recv().map_err(|_| Failure::general("the stream ended without a result"))?;
        match first {
            Done::Stream(Ok(Ended::Detached)) => {
                stop(&wait_socket);
                Ok(())
            }
            Done::Stream(Err(e)) => {
                stop(&wait_socket);
                Err(e)
            }
            Done::Stream(Ok(Ended::Finished)) => loop {
                match rx.recv() {
                    Ok(Done::Status(outcome)) => break lifecycle::exit_with(lifecycle::status_of(outcome)),
                    Ok(Done::Stream(_)) => continue,
                    Err(_) => break Ok(()),
                }
            },
            Done::Status(outcome) => {
                if !attached.stdout && attached.stderr.is_none() {
                    let _ = stream_socket.shutdown(std::net::Shutdown::Both);
                }
                let _ = streamer.join();
                lifecycle::exit_with(lifecycle::status_of(outcome))
            }
        }
    })
}

fn start(cli: &mut Cli, id: &str) -> Result<(), ApiError> {
    cli.api().map_err(|f| ApiError::Protocol(f.message))?.request("POST", &format!("/containers/{id}/start"), &Query::new(), RequestBody::Empty).map(|_| ())
}
