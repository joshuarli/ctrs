//! `exec`: Docker's `cli/command/container/exec.go` and moby's
//! `ExecCreate`, `ExecStart`, `ExecAttach` and `ExecInspect`.

use serde_json::json;
use serde_json::Value;

use super::super::api::ApiError;
use super::super::api::Query;
use super::super::flags::Spec;
use super::super::streams;
use super::super::streams::Attached;
use super::super::streams::Ended;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::transport::RequestBody;
use super::super::value::decode_serde;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::attach::check_tty;
use super::copts;
use super::help;
use super::lifecycle;
use super::specs;

const FLAGS: &[Spec] = &[
    Spec::bool("detach", Some('d')),
    Spec::value("detach-keys", None, "string"),
    Spec::checked("env", Some('e'), "list", copts::check_env),
    Spec::value("env-file", None, "list"),
    Spec::bool("interactive", Some('i')),
    Spec::bool("privileged", None),
    Spec::bool("tty", Some('t')),
    Spec::value("user", Some('u'), "string"),
    Spec::value("workdir", Some('w'), "string"),
];

specs!(EXEC, CONTAINER_EXEC, "container", "exec", "[OPTIONS] CONTAINER COMMAND [ARG...]", help::EXEC, FLAGS, Arity::AtLeast(2), false, None);

pub fn exec(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_exec(cli, &EXEC, args)
}

pub fn container_exec(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_exec(cli, &CONTAINER_EXEC, args)
}

fn run_exec(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let container = parsed.args[0].clone();
    let detach = parsed.bool("detach");
    let tty = parsed.bool("tty");
    let env = copts::read_kv_env(&parsed.all("env-file"), &parsed.all("env"), &cli.env).map_err(Failure::general)?;
    let attach_stdin = !detach && parsed.bool("interactive");
    let flag_keys = parsed.last("detach-keys").unwrap_or("");
    let detach_keys = super::detach_keys(cli, flag_keys);
    streams::validate_detach_keys(flag_keys)?;
    super::inspect(cli.api()?, &container)?;
    if !detach {
        check_tty(attach_stdin, tty)?;
    }
    let console = |tty: bool| -> Option<[u16; 2]> {
        let (rows, cols) = streams::STDOUT.size();
        (tty && (rows != 0 || cols != 0)).then_some([rows, cols])
    };
    let mut create = json!({
        "User": parsed.last("user").unwrap_or(""),
        "Privileged": parsed.bool("privileged"),
        "Tty": tty,
        "AttachStdin": attach_stdin,
        "AttachStderr": !detach,
        "AttachStdout": !detach,
        "DetachKeys": detach_keys,
        "Env": if env.is_empty() { Value::Null } else { json!(env) },
        "WorkingDir": parsed.last("workdir").unwrap_or(""),
        "Cmd": parsed.args[1..],
    });
    if let Some(size) = console(tty) {
        create["ConsoleSize"] = json!(size);
    }
    let id = super::trim_id("container", &container)?;
    let body = super::json_body(&create);
    let mut response = cli.api()?.request("POST", &format!("/containers/{id}/exec"), &Query::new(), RequestBody::Bytes { content_type: "application/json", data: &body })?;
    let created: Value = decode_serde(&response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?).map_err(Failure::general)?;
    let exec_id = created.get("Id").and_then(Value::as_str).unwrap_or("").to_owned();
    if exec_id.is_empty() {
        return Err(Failure::general("exec ID empty"));
    }
    let mut start = json!({"Detach": detach, "Tty": tty});
    if let Some(size) = console(tty) {
        start["ConsoleSize"] = json!(size);
    }
    let body = super::json_body(&start);
    if detach {
        cli.api()?.request("POST", &format!("/exec/{exec_id}/start"), &Query::new(), RequestBody::Bytes { content_type: "application/json", data: &body })?;
        return Ok(());
    }
    let attached = Attached { stdin: attach_stdin, stdout: true, stderr: Some(if tty { streams::STDOUT } else { streams::STDERR }), tty, detach_keys };
    let response = cli.api()?.upgrade(&format!("/exec/{exec_id}/start"), &Query::new(), "application/json", &body)?;
    let conn = streams::Hijacked::from_response(response)?;
    signals.set_on_terminate(OnTerminate::ExitZero);
    let mut signals = signals;
    if tty && streams::STDIN.is_terminal() {
        let api = cli.api()?.clone();
        signals.monitor_size(&api, &exec_id, true)?;
    }
    match streams::stream(conn, &attached, &cli.env.clone())? {
        Ended::Detached => return Err(Failure::general("read escape sequence")),
        Ended::Finished => {}
    }
    signals.set_on_terminate(OnTerminate::ExitWithSignal);
    match cli.api()?.get_body(&format!("/exec/{exec_id}/json"), &Query::new(), 1 << 20) {
        Ok(body) => {
            let inspect: Value = decode_serde(&body).map_err(Failure::general)?;
            lifecycle::exit_with(inspect.get("ExitCode").and_then(Value::as_i64).unwrap_or(0))
        }
        Err(ApiError::Connect(_)) => Err(Failure::new(255, "")),
        Err(e) => Err(Failure::from(e)),
    }
}
