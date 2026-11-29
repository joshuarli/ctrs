//! `logs`: Docker's `cli/command/container/logs.go` and moby's
//! `ContainerLogs`. The body streams to the terminal as it arrives, with no
//! deadline, so `--follow` waits as long as the container runs.

use super::super::api::Query;
use super::super::flags::Spec;
use super::super::streams;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::help;
use super::specs;
use super::super::units;

const FLAGS: &[Spec] = &[
    Spec::bool("details", None),
    Spec::bool("follow", Some('f')),
    Spec::value("since", None, "string"),
    Spec::value("tail", Some('n'), "string"),
    Spec::bool("timestamps", Some('t')),
    Spec::value("until", None, "string"),
];

specs!(LOGS, CONTAINER_LOGS, "container", "logs", "[OPTIONS] CONTAINER", help::LOGS, FLAGS, Arity::Exactly(1), true, None);

pub fn logs(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_logs(cli, &LOGS, args)
}

pub fn container_logs(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_logs(cli, &CONTAINER_LOGS, args)
}

fn run_logs(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let c = super::inspect(cli.api()?, &parsed.args[0])?;
    let id = c.get("Id").and_then(serde_json::Value::as_str).unwrap_or(&parsed.args[0]).to_owned();
    let tty = super::flag_at(&c, &["Config", "Tty"]);
    let now = units::now_nanos();
    let offset = units::local_offset(now.div_euclid(1_000_000_000) as i64);
    let mut query = Query::new();
    query.push("stdout", "1");
    query.push("stderr", "1");
    for (flag, key) in [("since", "since"), ("until", "until")] {
        if let Some(value) = parsed.last(flag).filter(|v| !v.is_empty()) {
            let ts = units::get_timestamp(value, now, offset).map_err(|e| Failure::general(format!("invalid value for \"{key}\": {e}")))?;
            query.push(key, ts);
        }
    }
    if parsed.bool("timestamps") {
        query.push("timestamps", "1");
    }
    if parsed.bool("details") {
        query.push("details", "1");
    }
    if parsed.bool("follow") {
        query.push("follow", "1");
    }
    match parsed.last("tail").unwrap_or("all") {
        "" | "all" => {}
        tail => query.push("tail", tail),
    }
    let mut response = cli.api()?.get(&format!("/containers/{id}/logs"), &query)?;
    if tty {
        streams::copy_raw(&mut response.body, &mut streams::STDOUT.clone())?;
    } else {
        streams::demux(&mut response.body, &mut streams::STDOUT.clone(), &mut streams::STDERR.clone())?;
    }
    Ok(())
}
