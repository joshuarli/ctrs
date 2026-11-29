//! Container commands that are not lifecycle or stream commands (lane C3
//! owns those): `commit`, `diff`, `pause`, `port`, `rename`, `top`,
//! `unpause` and `update`, from Docker's `cli/command/container`.

use super::api::ApiError;
use super::api::Query;
use super::flags::Spec;
use super::format;
use super::opts;
use super::reference::Named;
use super::tabwriter::TabWriter;
use super::transport::RequestBody;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const COMMIT_FLAGS: &[Spec] = &[Spec::value("author", Some('a'), "string"), Spec::value("change", Some('c'), "list"), Spec::value("message", Some('m'), "string"), Spec::bool("no-pause", None), Spec::bool("pause", Some('p'))];

const UPDATE_FLAGS: &[Spec] = &[
    Spec::value("blkio-weight", None, "uint16"),
    Spec::value("cpu-period", None, "int"),
    Spec::value("cpu-quota", None, "int"),
    Spec::value("cpu-rt-period", None, "int"),
    Spec::value("cpu-rt-runtime", None, "int"),
    Spec::value("cpu-shares", Some('c'), "int"),
    Spec::value("cpus", None, "decimal"),
    Spec::value("cpuset-cpus", None, "string"),
    Spec::value("cpuset-mems", None, "string"),
    Spec::value("kernel-memory", None, "bytes"),
    Spec::value("memory", Some('m'), "bytes"),
    Spec::value("memory-reservation", None, "bytes"),
    Spec::value("memory-swap", None, "bytes"),
    Spec::value("pids-limit", None, "int"),
    Spec::value("restart", None, "string"),
];

macro_rules! pair {
    ($top:ident, $nested:ident, $name:literal, $usage:literal, $help:ident, $flags:expr, $arity:expr, $interspersed:expr) => {
        const $top: CommandSpec = CommandSpec { path: $name, usage: concat!($name, " ", $usage), help: $help, flags: $flags, arity: $arity, interspersed: $interspersed, older_help: None };
        const $nested: CommandSpec = CommandSpec { path: concat!("container ", $name), usage: concat!("container ", $name, " ", $usage), help: $help, flags: $flags, arity: $arity, interspersed: $interspersed, older_help: None };
    };
}

pair!(COMMIT, CONTAINER_COMMIT, "commit", "[OPTIONS] CONTAINER [REPOSITORY[:TAG]]", COMMIT_HELP, COMMIT_FLAGS, Arity::Between(1, 2), false);
pair!(DIFF, CONTAINER_DIFF, "diff", "CONTAINER", DIFF_HELP, &[], Arity::Exactly(1), true);
pair!(PAUSE, CONTAINER_PAUSE, "pause", "CONTAINER [CONTAINER...]", PAUSE_HELP, &[], Arity::AtLeast(1), true);
pair!(PORT, CONTAINER_PORT, "port", "CONTAINER [PRIVATE_PORT[/PROTO]]", PORT_HELP, &[], Arity::Between(1, 2), true);
pair!(RENAME, CONTAINER_RENAME, "rename", "CONTAINER NEW_NAME", RENAME_HELP, &[], Arity::Exactly(2), true);
pair!(TOP, CONTAINER_TOP, "top", "CONTAINER [ps OPTIONS]", TOP_HELP, &[], Arity::AtLeast(1), false);
pair!(UNPAUSE, CONTAINER_UNPAUSE, "unpause", "CONTAINER [CONTAINER...]", UNPAUSE_HELP, &[], Arity::AtLeast(1), true);
pair!(UPDATE, CONTAINER_UPDATE, "update", "[OPTIONS] CONTAINER [CONTAINER...]", UPDATE_HELP, UPDATE_FLAGS, Arity::AtLeast(1), true);

fn trim_id(id: &str) -> Result<String, Failure> {
    let id = id.trim();
    if id.is_empty() {
        return Err(Failure::general("invalid container name or ID: value is empty"));
    }
    Ok(id.to_owned())
}

fn api_err(f: Failure) -> ApiError {
    ApiError::Connect(f.message)
}

pub fn commit(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_commit(cli, &COMMIT, args)
}

pub fn container_commit(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_commit(cli, &CONTAINER_COMMIT, args)
}

fn run_commit(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    if parsed.is_set("pause") {
        cli.out("Flag --pause has been deprecated, and enabled by default. Use --no-pause to disable pausing during commit.\n")?;
    }
    let mut no_pause = parsed.bool("no-pause");
    if parsed.is_set("pause") {
        if parsed.is_set("no-pause") {
            return Err(Failure::general("conflicting options: --no-pause and --pause cannot be used together"));
        }
        no_pause = !parsed.bool("pause");
    }
    let container = trim_id(&parsed.args[0])?;
    let mut query = Query::new();
    query.push("container", container);
    if let Some(reference) = parsed.args.get(1).filter(|r| !r.is_empty()) {
        let named = Named::parse(reference).map_err(Failure::general)?;
        if named.digest.is_some() {
            return Err(Failure::general("refusing to create a tag with a digest reference"));
        }
        let named = named.tag_name_only();
        query.push("repo", named.name());
        if let Some(tag) = &named.tag {
            query.push("tag", tag.clone());
        }
    }
    for (flag, key) in [("message", "comment"), ("author", "author")] {
        let value = parsed.last(flag).unwrap_or("");
        if !value.is_empty() {
            query.push(key, value);
        }
    }
    for change in parsed.all("change") {
        query.push("changes", change);
    }
    if no_pause {
        query.push("pause", "0");
    }
    let api = cli.api()?;
    let mut response = api.request("POST", "/commit", &query, RequestBody::Empty)?;
    let body = response.body.read_to_end_limited(1 << 20).map_err(|e| Failure::general(e.to_string()))?;
    let id = parse_json(&body).map_err(|e| Failure::general(e.0))?.get("Id").map(|v| v.text().to_owned()).unwrap_or_default();
    cli.out(&format!("{id}\n"))
}

pub fn diff(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_diff(cli, &DIFF, args)
}

pub fn container_diff(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_diff(cli, &CONTAINER_DIFF, args)
}

fn run_diff(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let id = trim_id(&parsed.args[0])?;
    let api = cli.api()?;
    let body = api.get_body(&format!("/containers/{id}/changes"), &Query::new(), 256 << 20)?;
    let changes = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let rows: Vec<Value> = changes
        .as_list()
        .iter()
        .map(|c| {
            let kind = match c.get("Kind").and_then(Value::as_i64) {
                Some(0) => "C".to_owned(),
                Some(1) => "A".to_owned(),
                Some(2) => "D".to_owned(),
                _ => String::new(),
            };
            format::context("*container.diffContext", vec![("Type", Value::Str(kind)), ("Path", Value::str(c.get("Path").map(Value::text).unwrap_or("")))], Vec::new())
        })
        .collect();
    let header = format::header(&[("Type", "CHANGE TYPE"), ("Path", "PATH")]);
    format::write(cli, "{{.Type}} {{.Path}}", &header, &rows)
}

pub fn pause(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    each_container(cli, &PAUSE, args, "pause")
}

pub fn container_pause(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    each_container(cli, &CONTAINER_PAUSE, args, "pause")
}

pub fn unpause(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    each_container(cli, &UNPAUSE, args, "unpause")
}

pub fn container_unpause(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    each_container(cli, &CONTAINER_UNPAUSE, args, "unpause")
}

/// `parallelOperation`, one container at a time in the given order: each
/// name that succeeded is printed, and the errors are joined.
fn each_container(cli: &mut Cli, spec: &CommandSpec, args: &[String], action: &str) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let mut errors = Vec::new();
    for name in &parsed.args {
        let result = trim_id(name).map_err(|f| f.message).and_then(|id| {
            let api = cli.api().map_err(|f| f.message)?;
            api.request("POST", &format!("/containers/{id}/{action}"), &Query::new(), RequestBody::Empty).map(drop).map_err(|e| e.message().to_owned())
        });
        match result {
            Ok(()) => cli.out(&format!("{name}\n"))?,
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

pub fn port(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_port(cli, &PORT, args)
}

pub fn container_port(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_port(cli, &CONTAINER_PORT, args)
}

fn run_port(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let name = parsed.args[0].clone();
    let id = trim_id(&name)?;
    let api = cli.api()?;
    let body = api.get_body(&format!("/containers/{id}/json"), &Query::new(), 64 << 20)?;
    let container = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let ports: Vec<(String, Vec<Value>)> = match container.get("NetworkSettings").and_then(|n| n.get("Ports")) {
        Some(Value::Map(entries)) => entries.iter().map(|(k, v)| (k.clone(), v.as_list().to_vec())).collect(),
        _ => Vec::new(),
    };
    let frontend = |f: &Value| join_host_port(f.get("HostIp").map(Value::text).unwrap_or(""), f.get("HostPort").map(Value::text).unwrap_or(""));
    let mut out = Vec::new();
    if let Some(wanted) = parsed.args.get(1) {
        let key = parse_port(wanted)?;
        let frontends = ports.iter().find(|(k, _)| *k == key).map(|(_, f)| f.clone()).unwrap_or_default();
        if frontends.is_empty() {
            return Err(Failure::general(format!("no public port '{wanted}' published for {name}")));
        }
        out.extend(frontends.iter().map(frontend));
    } else {
        for (from, frontends) in &ports {
            for f in frontends {
                out.push(format!("{from} -> {}", frontend(f)));
            }
        }
    }
    if out.is_empty() {
        return Ok(());
    }
    out.sort_by(|a, b| opts::natural_cmp(a, b));
    cli.out(&format!("{}\n", out.join("\n")))
}

/// `net.JoinHostPort` of a `netip.Addr`'s text: an address that did not
/// parse prints as Go's zero `Addr` does.
fn join_host_port(host: &str, port: &str) -> String {
    let host = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => "invalid IP".to_owned(),
    };
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// `network.ParsePort`: `PORT[/PROTO]`, as the API keys ports.
fn parse_port(text: &str) -> Result<String, Failure> {
    let (port, proto) = text.split_once('/').unwrap_or((text, "tcp"));
    let proto = if proto.is_empty() { "tcp" } else { proto };
    let valid = !port.is_empty() && port.parse::<u16>().is_ok() && port.bytes().all(|b| b.is_ascii_digit());
    if !valid {
        return Err(Failure::general(format!("invalid port '{port}': invalid syntax")));
    }
    if !matches!(proto.to_lowercase().as_str(), "tcp" | "udp" | "sctp") {
        return Err(Failure::general(format!("invalid protocol '{proto}'")));
    }
    Ok(format!("{}/{}", port.parse::<u16>().unwrap_or(0), proto.to_lowercase()))
}

pub fn rename(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_rename(cli, &RENAME, args)
}

pub fn container_rename(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_rename(cli, &CONTAINER_RENAME, args)
}

fn run_rename(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let fail = |e: String| Failure::general(format!("failed to rename container: {e}"));
    let id = trim_id(&parsed.args[0]).map_err(|f| fail(f.message))?;
    let new_name = parsed.args[1].trim().to_owned();
    if new_name.is_empty() || new_name.trim_start_matches('/').is_empty() {
        return Err(fail("new name cannot be blank".to_owned()));
    }
    let mut query = Query::new();
    query.push("name", new_name);
    let api = cli.api()?;
    api.request("POST", &format!("/containers/{id}/rename"), &query, RequestBody::Empty).map_err(|e| fail(e.message().to_owned()))?;
    Ok(())
}

pub fn top(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_top(cli, &TOP, args)
}

pub fn container_top(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_top(cli, &CONTAINER_TOP, args)
}

fn run_top(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let id = trim_id(&parsed.args[0])?;
    let mut query = Query::new();
    if parsed.args.len() > 1 {
        query.push("ps_args", parsed.args[1..].join(" "));
    }
    let api = cli.api()?;
    let body = api.get_body(&format!("/containers/{id}/top"), &query, 64 << 20)?;
    let top = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let titles: Vec<String> = top.get("Titles").map(Value::as_list).unwrap_or_default().iter().map(|t| t.text().to_owned()).collect();
    let mut writer = TabWriter::new(20, 3, b' ');
    writer.write(&format!("{}\n", titles.join("\t")));
    for process in top.get("Processes").map(Value::as_list).unwrap_or_default() {
        let fields: Vec<&str> = process.as_list().iter().map(Value::text).collect();
        writer.write(&format!("{}\n", fields.join("\t")));
    }
    cli.out_bytes(&writer.finish())
}

pub fn update(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_update(cli, &UPDATE, args)
}

pub fn container_update(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_update(cli, &CONTAINER_UPDATE, args)
}

fn run_update(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let bad = |cli: &Cli, long: &str, value: &str, e: &str| opts::invalid_flag(cli, spec, opts::flag(UPDATE_FLAGS, long), value, e);
    let int = |cli: &Cli, long: &str| -> Result<i64, Failure> {
        match parsed.last(long) {
            Some(v) => super::flags::parse_int(opts::flag(UPDATE_FLAGS, long), v).map_err(|e| opts::usage_error(cli, spec, &e)),
            None => Ok(0),
        }
    };
    let bytes = |cli: &Cli, long: &str, swap: bool| -> Result<i64, Failure> {
        match parsed.last(long) {
            Some("-1") if swap => Ok(-1),
            Some(v) => super::units::ram_in_bytes(v).map_err(|e| bad(cli, long, v, &e)),
            None => Ok(0),
        }
    };
    let blkio = match parsed.last("blkio-weight") {
        Some(v) => super::units::parse_uint(v, 16).map_err(|e| bad(cli, "blkio-weight", v, &e))? as u16,
        None => 0,
    };
    let (cpu_period, cpu_quota, rt_period, rt_runtime, shares, pids) = (int(cli, "cpu-period")?, int(cli, "cpu-quota")?, int(cli, "cpu-rt-period")?, int(cli, "cpu-rt-runtime")?, int(cli, "cpu-shares")?, int(cli, "pids-limit")?);
    let (memory, reservation, swap) = (bytes(cli, "memory", false)?, bytes(cli, "memory-reservation", false)?, bytes(cli, "memory-swap", true)?);
    bytes(cli, "kernel-memory", false)?;
    let cpus = match parsed.last("cpus") {
        Some(v) => super::units::nano_cpus(v).map_err(|e| bad(cli, "cpus", v, &e))?,
        None => 0,
    };
    if parsed.is_set("kernel-memory") {
        cli.out("Flag --kernel-memory has been deprecated, and no longer supported by the kernel\n")?;
    }
    for (flag, version) in [("cpu-rt-period", "1.25"), ("cpu-rt-runtime", "1.25"), ("pids-limit", "1.40"), ("cpus", "1.29")] {
        opts::require_version(cli, parsed.is_set(flag), flag, version)?;
    }
    if parsed.flags.is_empty() {
        return Err(Failure::general("you must provide one or more flags when using this command"));
    }
    let restart = parsed.last("restart").unwrap_or("");
    let (restart_name, restart_count) = if restart.is_empty() { (String::new(), 0) } else { opts::restart_policy(restart).map_err(Failure::general)? };
    let body = serde_json::json!({
        "CpuShares": shares,
        "Memory": memory,
        "NanoCpus": cpus,
        "CgroupParent": "",
        "BlkioWeight": blkio,
        "BlkioWeightDevice": null,
        "BlkioDeviceReadBps": null,
        "BlkioDeviceWriteBps": null,
        "BlkioDeviceReadIOps": null,
        "BlkioDeviceWriteIOps": null,
        "CpuPeriod": cpu_period,
        "CpuQuota": cpu_quota,
        "CpuRealtimePeriod": rt_period,
        "CpuRealtimeRuntime": rt_runtime,
        "CpusetCpus": parsed.last("cpuset-cpus").unwrap_or(""),
        "CpusetMems": parsed.last("cpuset-mems").unwrap_or(""),
        "Devices": null,
        "DeviceCgroupRules": null,
        "DeviceRequests": null,
        "MemoryReservation": reservation,
        "MemorySwap": swap,
        "MemorySwappiness": null,
        "OomKillDisable": null,
        "PidsLimit": if pids == 0 { serde_json::Value::Null } else { pids.into() },
        "Ulimits": null,
        "CpuCount": 0,
        "CpuPercent": 0,
        "IOMaximumIOps": 0,
        "IOMaximumBandwidth": 0,
        "RestartPolicy": { "Name": restart_name, "MaximumRetryCount": restart_count },
    })
    .to_string();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    for name in &parsed.args {
        match update_one(cli, name, &body) {
            Ok(w) => {
                cli.out(&format!("{name}\n"))?;
                warnings.extend(w);
            }
            Err(e) => errors.push(e.message().to_owned()),
        }
    }
    if !warnings.is_empty() {
        cli.out(&format!("{}\n", warnings.join("\n")))?;
    }
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

fn update_one(cli: &mut Cli, name: &str, body: &str) -> Result<Vec<String>, ApiError> {
    let id = trim_id(name).map_err(|f| ApiError::Status { status: 400, message: f.message })?;
    let api = cli.api().map_err(api_err)?;
    let mut response = api.request("POST", &format!("/containers/{id}/update"), &Query::new(), RequestBody::Bytes { content_type: "application/json", data: body.as_bytes() })?;
    let answer = response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?;
    let value = parse_json(&answer).map_err(|e| ApiError::Protocol(e.0))?;
    Ok(value.get("Warnings").map(Value::as_list).unwrap_or_default().iter().map(|w| w.text().to_owned()).collect())
}

const COMMIT_HELP: &str = "Create a new image from a container's changes

Aliases:
  {program} container commit, {program} commit

Options:
  -a, --author string    Author (e.g., \"John Hannibal Smith
                         <hannibal@a-team.com>\")
  -c, --change list      Apply Dockerfile instruction to the created image
  -m, --message string   Commit message
      --no-pause         Disable pausing container during commit
";

const DIFF_HELP: &str = "Inspect changes to files or directories on a container's filesystem

Aliases:
  {program} container diff, {program} diff
";

const PAUSE_HELP: &str = "Pause all processes within one or more containers

Aliases:
  {program} container pause, {program} pause
";

const PORT_HELP: &str = "List port mappings or a specific mapping for the container

Aliases:
  {program} container port, {program} port
";

const RENAME_HELP: &str = "Rename a container

Aliases:
  {program} container rename, {program} rename
";

const TOP_HELP: &str = "Display the running processes of a container

Aliases:
  {program} container top, {program} top
";

const UNPAUSE_HELP: &str = "Unpause all processes within one or more containers

Aliases:
  {program} container unpause, {program} unpause
";

const UPDATE_HELP: &str = "Update configuration of one or more containers

Aliases:
  {program} container update, {program} update

Options:
      --blkio-weight uint16        Block IO (relative weight), between 10
                                   and 1000, or 0 to disable (default 0)
      --cpu-period int             Limit CPU CFS (Completely Fair
                                   Scheduler) period
      --cpu-quota int              Limit CPU CFS (Completely Fair
                                   Scheduler) quota
      --cpu-rt-period int          Limit the CPU real-time period in
                                   microseconds
      --cpu-rt-runtime int         Limit the CPU real-time runtime in
                                   microseconds
  -c, --cpu-shares int             CPU shares (relative weight)
      --cpus decimal               Number of CPUs
      --cpuset-cpus string         CPUs in which to allow execution (0-3, 0,1)
      --cpuset-mems string         MEMs in which to allow execution (0-3, 0,1)
  -m, --memory bytes               Memory limit
      --memory-reservation bytes   Memory soft limit
      --memory-swap bytes          Swap limit equal to memory plus swap:
                                   -1 to enable unlimited swap
      --pids-limit int             Tune container pids limit (set -1 for
                                   unlimited)
      --restart string             Restart policy to apply when a
                                   container exits
";

const PRUNE: CommandSpec = CommandSpec {
    path: "container prune",
    usage: "container prune [OPTIONS]",
    help: "Remove all stopped containers

Options:
      --filter filter   Provide filter values (e.g. \"until=<timestamp>\")
  -f, --force           Do not prompt for confirmation
",
    flags: &[Spec::value("filter", None, "filter"), Spec::bool("force", Some('f'))],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

const PRUNE_WARNING: &str = "WARNING! This will remove all stopped containers.\nAre you sure you want to continue?";

/// `container prune`: Docker's `cli/command/container/prune.go`.
pub fn container_prune(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &PRUNE, args)? else { return Ok(()) };
    let filters = super::ps::filters_named(cli, &PRUNE, "--filter", &parsed.all("filter"))?;
    opts::require_command_version(cli, "container prune", "1.25")?;
    let filters = super::prune::with_config(cli, filters);
    if !parsed.bool("force") && !opts::confirm(cli, PRUNE_WARNING)? {
        return Ok(());
    }
    let (space, output) = super::prune::run(cli, super::prune::Kind::Container, false, &filters).map_err(Failure::from)?;
    if !output.is_empty() {
        cli.out(&format!("{output}\n"))?;
    }
    cli.out(&super::prune::total(space))
}
