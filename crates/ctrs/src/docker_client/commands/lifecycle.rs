//! `start`, `stop`, `restart`, `kill`, `wait` and `rm`: Docker's
//! `cli/command/container/{start,stop,restart,kill,wait,rm,utils}.go`.

use super::super::api::Api;
use super::super::api::ApiError;
use super::super::api::Query;
use super::super::flags::Spec;
use super::super::streams;
use super::super::streams::Attached;
use super::super::streams::Ended;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::transport::RequestBody;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::help;
use super::specs;
use super::units;
use super::Needs;

const START_FLAGS: &[Spec] = &[Spec::bool("attach", Some('a')), Spec::value("checkpoint", None, "string"), Spec::value("checkpoint-dir", None, "string"), Spec::value("detach-keys", None, "string"), Spec::bool("interactive", Some('i'))];
const STOP_FLAGS: &[Spec] = &[Spec::value("signal", Some('s'), "string"), Spec::checked("time", None, "int", units::check_int), Spec::checked("timeout", Some('t'), "int", units::check_int)];
const KILL_FLAGS: &[Spec] = &[Spec::value("signal", Some('s'), "string")];
const RM_FLAGS: &[Spec] = &[Spec::bool("force", Some('f')), Spec::bool("link", Some('l')), Spec::bool("volumes", Some('v'))];

specs!(START, CONTAINER_START, "container", "start", "[OPTIONS] CONTAINER [CONTAINER...]", help::START, START_FLAGS, Arity::AtLeast(1), true, None);
specs!(STOP, CONTAINER_STOP, "container", "stop", "[OPTIONS] CONTAINER [CONTAINER...]", help::STOP, STOP_FLAGS, Arity::AtLeast(1), true, None);
specs!(RESTART, CONTAINER_RESTART, "container", "restart", "[OPTIONS] CONTAINER [CONTAINER...]", help::RESTART, STOP_FLAGS, Arity::AtLeast(1), true, None);
specs!(KILL, CONTAINER_KILL, "container", "kill", "[OPTIONS] CONTAINER [CONTAINER...]", help::KILL, KILL_FLAGS, Arity::AtLeast(1), true, None);
specs!(WAIT, CONTAINER_WAIT, "container", "wait", "CONTAINER [CONTAINER...]", help::WAIT, &[], Arity::AtLeast(1), true, None);
specs!(RM, CONTAINER_RM, "container", "rm", "[OPTIONS] CONTAINER [CONTAINER...]", help::RM, RM_FLAGS, Arity::AtLeast(1), true, None);

pub fn start(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_start(cli, &START, args)
}

pub fn container_start(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_start(cli, &CONTAINER_START, args)
}

pub fn stop(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_stop(cli, &STOP, args, false)
}

pub fn container_stop(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_stop(cli, &CONTAINER_STOP, args, false)
}

pub fn restart(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_stop(cli, &RESTART, args, true)
}

pub fn container_restart(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_stop(cli, &CONTAINER_RESTART, args, true)
}

pub fn kill(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_kill(cli, &KILL, args)
}

pub fn container_kill(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_kill(cli, &CONTAINER_KILL, args)
}

pub fn wait(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_wait(cli, &WAIT, args)
}

pub fn container_wait(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_wait(cli, &CONTAINER_WAIT, args)
}

pub fn rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_rm(cli, &RM, args)
}

pub fn container_rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_rm(cli, &CONTAINER_RM, args)
}

/// pflag's notice for a deprecated flag that was given, on stdout, where
/// the Docker CLI's commands print it.
pub fn deprecated(cli: &mut Cli, parsed: &super::super::flags::Parsed, flag: &str, note: &str) -> Result<(), Failure> {
    for _ in parsed.flags.iter().filter(|(name, _)| *name == flag) {
        cli.out(&format!("Flag --{flag} has been deprecated, {note}\n"))?;
    }
    Ok(())
}

/// The wait for a container's next exit (or its removal), sent before the
/// container starts so a quick exit is not missed: `waitExitOrRemoved`.
pub struct ExitWait {
    response: Result<super::super::transport::Response, ApiError>,
}

impl std::fmt::Debug for ExitWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExitWait").field("sent", &self.response.is_ok()).finish()
    }
}

impl ExitWait {
    pub fn send(api: &mut Api, id: &str, removed: bool) -> ExitWait {
        let mut query = Query::new();
        query.push("condition", if removed { "removed" } else { "next-exit" });
        ExitWait { response: api.request("POST", &format!("/containers/{id}/wait"), &query, RequestBody::Empty) }
    }

    /// A handle that ends the wait from another thread.
    pub fn canceller(&self) -> Option<std::os::unix::net::UnixStream> {
        self.response.as_ref().ok().and_then(|r| r.body.socket().try_clone().ok())
    }

    /// The exit status, or the line Docker logs when the wait failed.
    pub fn outcome(self) -> Result<i64, String> {
        match self.response.and_then(read_wait) {
            Ok((code, None)) => Ok(code),
            Ok((_, Some(message))) => Err(format!("Error waiting for container: {message}")),
            Err(e) => Err(format!("error waiting for container: {}", e.message())),
        }
    }

    /// The exit status; 125, after Docker's log line, when the wait failed.
    pub fn status(self) -> i64 {
        status_of(self.outcome())
    }
}

/// An outcome's exit status, logging a failed wait as Docker does.
pub fn status_of(outcome: Result<i64, String>) -> i64 {
    outcome.unwrap_or_else(|line| {
        log_error(&line);
        125
    })
}

/// logrus's line for an error, as the Docker CLI logs it on stderr.
pub fn log_error(message: &str) {
    let line = if streams::STDERR.is_terminal() { format!("ERRO[0000] {message}\n") } else { format!("time=\"{}\" level=error msg=\"{}\"\n", rfc3339_now(), message.replace('\\', "\\\\").replace('"', "\\\"")) };
    streams::write_stderr(line.as_bytes());
}

fn rfc3339_now() -> String {
    let secs = units::now_nanos().div_euclid(1_000_000_000) as i64;
    let offset = units::local_offset(secs);
    let t = (secs + i64::from(offset)) as libc::time_t;
    // SAFETY: tm is a plain C struct; all zeroes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: gmtime_r reads one time_t and writes one tm, both live here.
    unsafe { libc::gmtime_r(&t, &mut tm) };
    let zone = if offset == 0 { "Z".to_owned() } else { format!("{}{:02}:{:02}", if offset < 0 { '-' } else { '+' }, offset.abs() / 3600, offset.abs() % 3600 / 60) };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// A wait answer: `{"StatusCode":N,"Error":{"Message":"..."}}`.
fn read_wait(mut response: super::super::transport::Response) -> Result<(i64, Option<String>), ApiError> {
    let body = response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?;
    let value: serde_json::Value = serde_json::from_slice(&body).map_err(|_| ApiError::Protocol(String::from_utf8_lossy(&body).into_owned()))?;
    let code = value.get("StatusCode").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let message = value.get("Error").and_then(|e| e.get("Message")).and_then(serde_json::Value::as_str).map(str::to_owned);
    Ok((code, message))
}

/// The status a command exits with for a container's exit code; Docker's
/// `os.Exit` keeps the low eight bits.
pub fn exit_with(code: i64) -> Result<(), Failure> {
    if code == 0 {
        return Ok(());
    }
    Err(Failure::new(code as u8, ""))
}

fn run_start(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let mut signals = Signals::install(OnTerminate::ExitWithSignal)?;
    super::check_supported(cli, &parsed, &[("checkpoint", Needs::Experimental), ("checkpoint-dir", Needs::Experimental)])?;
    let detach_keys = parsed.last("detach-keys").unwrap_or("").to_owned();
    streams::validate_detach_keys(&detach_keys)?;
    let checkpoint = parsed.last("checkpoint").unwrap_or("");
    let checkpoint_dir = parsed.last("checkpoint-dir").unwrap_or("");
    let containers = &parsed.args;
    if parsed.bool("attach") || parsed.bool("interactive") {
        if containers.len() > 1 {
            return Err(Failure::general("you cannot start and attach multiple containers at once"));
        }
        signals.set_on_terminate(OnTerminate::ExitZero);
        return start_attached(cli, &mut signals, &containers[0], parsed.bool("interactive"), &detach_keys, checkpoint, checkpoint_dir);
    }
    if !checkpoint.is_empty() {
        if containers.len() > 1 {
            return Err(Failure::general("you cannot restore multiple containers at once"));
        }
        return start_one(cli.api()?, &containers[0], checkpoint, checkpoint_dir).map_err(Failure::from);
    }
    let mut failed = Vec::new();
    for id in containers {
        match start_one(cli.api()?, id, "", "") {
            Ok(()) => cli.out(&format!("{id}\n"))?,
            Err(e) => {
                cli.err(&format!("{}\n", e.message()))?;
                failed.push(id.as_str());
            }
        }
    }
    if !failed.is_empty() {
        return Err(Failure::general(format!("failed to start containers: {}", failed.join(", "))));
    }
    Ok(())
}

fn start_one(api: &mut Api, id: &str, checkpoint: &str, checkpoint_dir: &str) -> Result<(), ApiError> {
    let id = super::trim_id("container", id)?;
    let mut query = Query::new();
    if !checkpoint.is_empty() {
        query.push("checkpoint", checkpoint);
    }
    if !checkpoint_dir.is_empty() {
        query.push("checkpoint-dir", checkpoint_dir);
    }
    api.request("POST", &format!("/containers/{id}/start"), &query, RequestBody::Empty).map(|_| ())
}

fn start_attached(cli: &mut Cli, signals: &mut Signals, container: &str, interactive: bool, detach_keys: &str, checkpoint: &str, checkpoint_dir: &str) -> Result<(), Failure> {
    let c = super::inspect(cli.api()?, container)?;
    let id = c.get("Id").and_then(serde_json::Value::as_str).unwrap_or(container).to_owned();
    let tty = super::flag_at(&c, &["Config", "Tty"]);
    let open_stdin = super::flag_at(&c, &["Config", "OpenStdin"]);
    let auto_remove = super::flag_at(&c, &["HostConfig", "AutoRemove"]);
    if !tty {
        let api = cli.api()?.clone();
        signals.forward_to(&api, &id)?;
    }
    let attached = Attached { stdin: interactive && open_stdin, stdout: true, stderr: Some(if tty { streams::STDOUT } else { streams::STDERR }), tty, detach_keys: detach_keys.to_owned() };
    let conn = attach_request(cli.api()?, &id, &attached, false)?;
    let shutdown = conn.socket().try_clone().map_err(|e| Failure::general(super::super::errno_text(&e)))?;
    let env = cli.env.clone();
    std::thread::scope(|scope| {
        let streamer = scope.spawn(|| streams::stream(conn, &attached, &env));
        let api = cli.api()?;
        let status = ExitWait::send(api, &id, auto_remove);
        if let Err(e) = start_one(api, &id, checkpoint, checkpoint_dir) {
            let _ = shutdown.shutdown(std::net::Shutdown::Both);
            let _ = streamer.join();
            if auto_remove {
                status.status();
            }
            return Err(Failure::from(e));
        }
        if tty && streams::STDOUT.is_terminal() {
            let api = api.clone();
            signals.monitor_size(&api, &id, false)?;
        }
        match streamer.join().unwrap_or_else(|_| Err(Failure::general("the stream thread panicked"))) {
            Ok(Ended::Detached) => Ok(()),
            Ok(Ended::Finished) => exit_with(status.status()),
            Err(e) => Err(e),
        }
    })
}

/// `POST /containers/ID/attach` upgraded to a raw stream, as
/// `ContainerAttach` sends it.
pub fn attach_request(api: &mut Api, id: &str, attached: &Attached, logs: bool) -> Result<streams::Hijacked, Failure> {
    let id = super::trim_id("container", id)?;
    let mut query = Query::new();
    query.push("stream", "1");
    if attached.stdin {
        query.push("stdin", "1");
    }
    if attached.stdout {
        query.push("stdout", "1");
    }
    if attached.stderr.is_some() {
        query.push("stderr", "1");
    }
    if !attached.detach_keys.is_empty() {
        query.push("detachKeys", attached.detach_keys.clone());
    }
    if logs {
        query.push("logs", "1");
    }
    let response = api.upgrade(&format!("/containers/{id}/attach"), &query, "text/plain", b"")?;
    streams::Hijacked::from_response(response)
}

fn run_stop(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String], restart: bool) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    deprecated(cli, &parsed, "time", "use --timeout instead")?;
    if parsed.is_set("time") && parsed.is_set("timeout") {
        return Err(Failure::general("conflicting options: cannot specify both --timeout and --time"));
    }
    let timeout = parsed.flags.iter().rev().find(|(name, _)| *name == "time" || *name == "timeout").map(|(_, v)| units::parse_int(v, 64).unwrap_or(0));
    let signal = parsed.last("signal").unwrap_or("").to_owned();
    let request = |api: &mut Api, id: &str| -> Result<(), ApiError> {
        let id = super::trim_id("container", id)?;
        let mut query = Query::new();
        if let Some(t) = timeout {
            query.push("t", t.to_string());
        }
        if !signal.is_empty() {
            query.push("signal", signal.clone());
        }
        let action = if restart { "restart" } else { "stop" };
        api.request("POST", &format!("/containers/{id}/{action}"), &query, RequestBody::Empty).map(|_| ())
    };
    let results = if restart {
        let mut results = Vec::new();
        for id in &parsed.args {
            results.push(request(cli.api()?, id));
        }
        results
    } else {
        cli.api()?.ping();
        super::parallel(cli, &parsed.args, request)?
    };
    report(cli, &parsed.args, results, false)
}

/// Prints each container whose operation succeeded, in argument order, and
/// fails with the joined errors of the others.
fn report(cli: &mut Cli, ids: &[String], results: Vec<Result<(), ApiError>>, skip_missing: bool) -> Result<(), Failure> {
    let mut errors = Vec::new();
    for (id, result) in ids.iter().zip(results) {
        match result {
            Ok(()) => cli.out(&format!("{id}\n"))?,
            Err(e) if skip_missing && e.is_not_found() => {}
            Err(e) => errors.push(e.message().to_owned()),
        }
    }
    super::joined(errors)
}

fn run_kill(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let signal = parsed.last("signal").unwrap_or("").to_owned();
    cli.api()?.ping();
    let results = super::parallel(cli, &parsed.args, |api, id| {
        let id = super::trim_id("container", id)?;
        let mut query = Query::new();
        if !signal.is_empty() {
            query.push("signal", signal.clone());
        }
        api.request("POST", &format!("/containers/{id}/kill"), &query, RequestBody::Empty).map(|_| ())
    })?;
    report(cli, &parsed.args, results, false)
}

fn run_wait(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let mut errors = Vec::new();
    for id in &parsed.args {
        let api = cli.api()?;
        let result = super::trim_id("container", id).and_then(|id| api.request("POST", &format!("/containers/{id}/wait"), &Query::new(), RequestBody::Empty)).and_then(read_wait);
        match result {
            Ok((code, _)) => cli.out(&format!("{code}\n"))?,
            Err(e) => errors.push(e.message().to_owned()),
        }
    }
    super::joined(errors)
}

fn run_rm(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let (volumes, link, force) = (parsed.bool("volumes"), parsed.bool("link"), parsed.bool("force"));
    cli.api()?.ping();
    let results = super::parallel(cli, &parsed.args, |api, id| {
        let id = id.trim_matches('/');
        if id.is_empty() {
            return Err(ApiError::Protocol("container name cannot be empty".to_owned()));
        }
        let id = super::trim_id("container", id)?;
        let mut query = Query::new();
        if volumes {
            query.push("v", "1");
        }
        if link {
            query.push("link", "1");
        }
        if force {
            query.push("force", "1");
        }
        api.request("DELETE", &format!("/containers/{id}"), &query, RequestBody::Empty).map(|_| ())
    })?;
    report(cli, &parsed.args, results, force)
}
