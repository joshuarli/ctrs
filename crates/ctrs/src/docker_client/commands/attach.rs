//! `attach`: Docker's `cli/command/container/attach.go`.

use super::super::api::ApiError;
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
use super::lifecycle;
use super::specs;

const FLAGS: &[Spec] = &[Spec::value("detach-keys", None, "string"), Spec::bool("no-stdin", None), Spec::bool("sig-proxy", None)];

specs!(ATTACH, CONTAINER_ATTACH, "container", "attach", "[OPTIONS] CONTAINER", help::ATTACH, FLAGS, Arity::Exactly(1), true, None);

pub fn attach(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_attach(cli, &ATTACH, args)
}

pub fn container_attach(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_attach(cli, &CONTAINER_ATTACH, args)
}

/// `inspectContainerAndCheckState`.
fn running(cli: &mut Cli, container: &str) -> Result<serde_json::Value, Failure> {
    let c = super::inspect(cli.api()?, container)?;
    if !super::flag_at(&c, &["State", "Running"]) {
        return Err(Failure::general("cannot attach to a stopped container, start it first"));
    }
    if super::flag_at(&c, &["State", "Paused"]) {
        return Err(Failure::general("cannot attach to a paused container, unpause it first"));
    }
    if super::flag_at(&c, &["State", "Restarting"]) {
        return Err(Failure::general("cannot attach to a restarting container, wait until it is running"));
    }
    Ok(c)
}

/// The Docker CLI's `CheckTty`.
pub fn check_tty(attach_stdin: bool, tty: bool) -> Result<(), Failure> {
    if tty && attach_stdin && !streams::STDIN.is_terminal() {
        return Err(Failure::general("cannot attach stdin to a TTY-enabled container because stdin is not a terminal"));
    }
    Ok(())
}

fn run_attach(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let mut signals = Signals::install(OnTerminate::Note)?;
    let detach_keys = super::detach_keys(cli, parsed.last("detach-keys").unwrap_or(""));
    streams::validate_detach_keys(&detach_keys)?;
    let no_stdin = parsed.bool("no-stdin");
    let proxy = parsed.last("sig-proxy").is_none_or(|v| v == "true");
    let container = parsed.args[0].clone();
    let wait = super::trim_id("container", &container).and_then(|id| cli.api().map_err(|e| ApiError::Protocol(e.message)).and_then(|api| api.request("POST", &format!("/containers/{id}/wait"), &super::super::api::Query::new(), RequestBody::Empty)));
    let c = running(cli, &container)?;
    let tty = super::flag_at(&c, &["Config", "Tty"]);
    check_tty(!no_stdin, tty)?;
    let attached = Attached {
        stdin: !no_stdin && super::flag_at(&c, &["Config", "OpenStdin"]),
        stdout: true,
        stderr: Some(streams::STDERR),
        tty,
        detach_keys,
    };
    if proxy && !tty {
        let api = cli.api()?.clone();
        signals.forward_to(&api, &container)?;
    }
    let conn = lifecycle::attach_request(cli.api()?, &container, &attached, false)?;
    running(cli, &container)?;
    if tty && streams::STDOUT.is_terminal() {
        let (rows, cols) = streams::STDOUT.size();
        let _ = streams::resize_to(cli.api()?, &container, false, rows.saturating_add(1), cols.saturating_add(1));
        let api = cli.api()?.clone();
        signals.monitor_size(&api, &container, false)?;
    }
    let ended = streams::stream(conn, &attached, &cli.env.clone());
    if signals.terminated().is_none() && ended? == Ended::Detached {
        return Err(Failure::general("read escape sequence"));
    }
    let mut response = wait?;
    let body = response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?;
    let value: serde_json::Value = serde_json::from_slice(&body).map_err(|_| Failure::general(String::from_utf8_lossy(&body).into_owned()))?;
    if let Some(message) = value.get("Error").and_then(|e| e.get("Message")).and_then(serde_json::Value::as_str) {
        return Err(Failure::general(message));
    }
    lifecycle::exit_with(value.get("StatusCode").and_then(serde_json::Value::as_i64).unwrap_or(0))
}
