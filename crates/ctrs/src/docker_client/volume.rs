//! `volume`: Docker's `cli/command/volume` (create, inspect, ls, prune, rm,
//! update) and `formatter/volume.go`. Help shows the cluster-volume flags
//! only to a swarm manager, or to an engine whose ping does not say, as
//! Docker's does.

use super::api::ApiError;
use super::api::Query;
use super::flags::Spec;
use super::format;
use super::inspect;
use super::opts;
use super::prune;
use super::ps;
use super::transport::RequestBody;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const CREATE_FLAGS: &[Spec] = &[
    Spec::value("availability", None, "string"),
    Spec::value("driver", Some('d'), "string"),
    Spec::value("group", None, "string"),
    Spec::value("label", None, "list"),
    Spec::value("limit-bytes", None, "bytes"),
    Spec::value("name", None, "string"),
    Spec::value("opt", Some('o'), "map"),
    Spec::value("required-bytes", None, "bytes"),
    Spec::value("scope", None, "string"),
    Spec::value("secret", None, "map"),
    Spec::value("sharing", None, "string"),
    Spec::value("topology-preferred", None, "list"),
    Spec::value("topology-required", None, "list"),
    Spec::value("type", None, "string"),
];

const CREATE_HELP_SWARM: &str = "Create a volume

Options:
      --availability string       Cluster Volume availability (\"active\",
                                  \"pause\", \"drain\") (default \"active\")
  -d, --driver string             Specify volume driver name (default \"local\")
      --group string              Cluster Volume group (cluster volumes)
      --label list                Set metadata for a volume
      --limit-bytes bytes         Minimum size of the Cluster Volume in bytes
  -o, --opt map                   Set driver specific options (default map[])
      --required-bytes bytes      Maximum size of the Cluster Volume in bytes
      --scope string              Cluster Volume access scope (\"single\",
                                  \"multi\") (default \"single\")
      --secret map                Cluster Volume secrets (default map[])
      --sharing string            Cluster Volume access sharing (\"none\",
                                  \"readonly\", \"onewriter\", \"all\")
                                  (default \"none\")
      --topology-preferred list   A topology that the Cluster Volume
                                  would be preferred in
      --topology-required list    A topology that the Cluster Volume must
                                  be accessible from
      --type string               Cluster Volume access type (\"mount\",
                                  \"block\") (default \"block\")
";

const CREATE_HELP: &str = "Create a volume

Options:
  -d, --driver string   Specify volume driver name (default \"local\")
      --label list      Set metadata for a volume
  -o, --opt map         Set driver specific options (default map[])
";

const CREATE: CommandSpec = CommandSpec { path: "volume create", usage: "volume create [OPTIONS] [VOLUME]", help: CREATE_HELP_SWARM, flags: CREATE_FLAGS, arity: Arity::AtMost(1), interspersed: true, older_help: None };

const INSPECT: CommandSpec = CommandSpec {
    path: "volume inspect",
    usage: "volume inspect [OPTIONS] VOLUME [VOLUME...]",
    help: "Display detailed information on one or more volumes

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
",
    flags: &[Spec::value("format", Some('f'), "string")],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: None,
};

const LS_HELP_SWARM: &str = "List volumes

Aliases:
  {program} volume ls, {program} volume list

Options:
      --cluster         Display only cluster volumes, and use cluster
                        volume list formatting
  -f, --filter filter   Provide filter values (e.g. \"dangling=true\")
      --format string   Format output using a custom template:
                        'table':            Print output in table format
                        with column headers (default)
                        'table TEMPLATE':   Print output in table format
                        using the given Go template
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
  -q, --quiet           Only display volume names
";

const LS_HELP: &str = "List volumes

Aliases:
  {program} volume ls, {program} volume list

Options:
  -f, --filter filter   Provide filter values (e.g. \"dangling=true\")
      --format string   Format output using a custom template:
                        'table':            Print output in table format
                        with column headers (default)
                        'table TEMPLATE':   Print output in table format
                        using the given Go template
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
  -q, --quiet           Only display volume names
";

const LS: CommandSpec = CommandSpec {
    path: "volume ls",
    usage: "volume ls [OPTIONS]",
    help: LS_HELP_SWARM,
    flags: &[Spec::bool("cluster", None), Spec::value("filter", Some('f'), "filter"), Spec::value("format", None, "string"), Spec::bool("quiet", Some('q'))],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

const PRUNE: CommandSpec = CommandSpec {
    path: "volume prune",
    usage: "volume prune [OPTIONS]",
    help: "Remove unused local volumes

Options:
  -a, --all             Remove all unused volumes, not just anonymous ones
      --filter filter   Provide filter values (e.g. \"label=<label>\")
  -f, --force           Do not prompt for confirmation
",
    flags: &[Spec::bool("all", Some('a')), Spec::value("filter", None, "filter"), Spec::bool("force", Some('f'))],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

const RM: CommandSpec = CommandSpec {
    path: "volume rm",
    usage: "volume rm [OPTIONS] VOLUME [VOLUME...]",
    help: "Remove one or more volumes. You cannot remove a volume that is in use by a container.

Aliases:
  {program} volume rm, {program} volume remove

Options:
  -f, --force   Force the removal of one or more volumes
",
    flags: &[Spec::bool("force", Some('f'))],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: None,
};

const UPDATE_HELP_SWARM: &str = "Update a volume (cluster volumes only)

Options:
      --availability string   Cluster Volume availability (\"active\",
                              \"pause\", \"drain\") (default \"active\")
";

const UPDATE: CommandSpec = CommandSpec {
    path: "volume update",
    usage: "volume update [OPTIONS] [VOLUME]",
    help: UPDATE_HELP_SWARM,
    flags: &[Spec::value("availability", None, "string")],
    arity: Arity::Exactly(1),
    interspersed: true,
    older_help: None,
};

const UNUSED_WARNING: &str = "WARNING! This will remove anonymous local volumes not used by at least one container.\nAre you sure you want to continue?";
const ALL_WARNING: &str = "WARNING! This will remove all local volumes not used by at least one container.\nAre you sure you want to continue?";

/// The spec with the help a non-manager engine shows: Docker hides the
/// swarm-manager flags when the ping says the engine is not a manager.
fn for_engine(cli: &mut Cli, spec: &CommandSpec, plain_help: &'static str, args: &[String]) -> CommandSpec {
    let asks_help = args.iter().take_while(|a| *a != "--").any(|a| a == "--help" || a == "-h" || a.starts_with("--help="));
    let mut out = CommandSpec { path: spec.path, usage: spec.usage, help: spec.help, flags: spec.flags, arity: spec.arity, interspersed: spec.interspersed, older_help: spec.older_help };
    if asks_help
        && let Ok(api) = cli.api()
        && let Some(ping) = api.ping()
        && let Some(swarm) = &ping.swarm
        && swarm.split_once('/').map(|(_, role)| role) != Some("manager")
    {
        out.help = plain_help;
    }
    out
}

fn trim_id(id: &str) -> Result<String, Failure> {
    let id = id.trim();
    if id.is_empty() {
        return Err(Failure::general("invalid volume name or ID: value is empty"));
    }
    Ok(id.to_owned())
}

pub fn create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = for_engine(cli, &CREATE, CREATE_HELP, args);
    let Some(parsed) = super::parse_command(cli, &spec, args)? else { return Ok(()) };
    let bad = |cli: &Cli, long: &str, value: &str, e: &str| opts::invalid_flag(cli, &CREATE, opts::flag(CREATE_FLAGS, long), value, e);
    for v in parsed.all("label") {
        opts::validate_label(v).map_err(|e| bad(cli, "label", v, &e))?;
    }
    let mut sizes = [0i64; 2];
    for (i, long) in ["required-bytes", "limit-bytes"].into_iter().enumerate() {
        if let Some(v) = parsed.last(long) {
            sizes[i] = super::units::ram_in_bytes(v).map_err(|e| bad(cli, long, v, &e))?;
        }
    }
    let mut name = parsed.last("name").unwrap_or("").to_owned();
    if let Some(arg) = parsed.args.first() {
        if !name.is_empty() {
            return Err(Failure::general("conflicting options: cannot specify a volume-name through both --name and as a positional arg"));
        }
        name = arg.clone();
    }
    for (flag, version) in [("group", "1.42"), ("scope", "1.42"), ("sharing", "1.42"), ("availability", "1.42"), ("type", "1.42"), ("secret", "1.42"), ("limit-bytes", "1.42"), ("required-bytes", "1.42"), ("topology-required", "1.42"), ("topology-preferred", "1.42")] {
        opts::require_version(cli, parsed.is_set(flag), flag, version)?;
    }
    let cluster = ["group", "scope", "sharing", "availability", "type", "secrets", "limit-bytes", "required-bytes"].iter().any(|f| parsed.is_set(f));
    let mut body = serde_json::Map::new();
    if cluster {
        let topologies = |long: &str| -> Vec<serde_json::Value> {
            parsed.all(long).iter().map(|t| serde_json::json!({ "Segments": opts::json_map(&opts::kv_map(&t.split(',').collect::<Vec<_>>())) })).collect()
        };
        let mut access = serde_json::Map::new();
        access.insert("Scope".to_owned(), parsed.last("scope").unwrap_or("single").into());
        access.insert("Sharing".to_owned(), parsed.last("sharing").unwrap_or("none").into());
        match parsed.last("type").unwrap_or("block") {
            "mount" => {
                access.insert("MountVolume".to_owned(), serde_json::json!({}));
            }
            "block" => {
                access.insert("BlockVolume".to_owned(), serde_json::json!({}));
            }
            _ => {}
        }
        let mut cvs = serde_json::Map::new();
        let group = parsed.last("group").unwrap_or("");
        if !group.is_empty() {
            cvs.insert("Group".to_owned(), group.into());
        }
        cvs.insert("AccessMode".to_owned(), serde_json::Value::Object(access));
        let mut reqs = serde_json::Map::new();
        for (key, long) in [("Requisite", "topology-required"), ("Preferred", "topology-preferred")] {
            let list = topologies(long);
            if !list.is_empty() {
                reqs.insert(key.to_owned(), serde_json::Value::Array(list));
            }
        }
        cvs.insert("AccessibilityRequirements".to_owned(), serde_json::Value::Object(reqs));
        cvs.insert("CapacityRange".to_owned(), serde_json::json!({ "RequiredBytes": sizes[0].max(0), "LimitBytes": sizes[1].max(0) }));
        let secrets: Vec<serde_json::Value> = opts::kv_map(&parsed.all("secret")).into_iter().map(|(k, v)| serde_json::json!({ "Key": k, "Secret": v })).collect();
        if !secrets.is_empty() {
            cvs.insert("Secrets".to_owned(), serde_json::Value::Array(secrets));
        }
        let availability = parsed.last("availability").unwrap_or("active");
        if !availability.is_empty() {
            cvs.insert("Availability".to_owned(), availability.into());
        }
        body.insert("ClusterVolumeSpec".to_owned(), serde_json::Value::Object(cvs));
    }
    let driver = parsed.last("driver").unwrap_or("local");
    if !driver.is_empty() {
        body.insert("Driver".to_owned(), driver.into());
    }
    let driver_opts = opts::kv_map(&parsed.all("opt"));
    if !driver_opts.is_empty() {
        body.insert("DriverOpts".to_owned(), opts::json_map(&driver_opts));
    }
    let labels = opts::kv_map(&parsed.all("label"));
    if !labels.is_empty() {
        body.insert("Labels".to_owned(), opts::json_map(&labels));
    }
    if !name.is_empty() {
        body.insert("Name".to_owned(), name.into());
    }
    let text = serde_json::Value::Object(body).to_string();
    let api = cli.api()?;
    let mut response = api.request("POST", "/volumes/create", &Query::new(), RequestBody::Bytes { content_type: "application/json", data: text.as_bytes() })?;
    let answer = response.body.read_to_end_limited(64 << 20).map_err(|e| Failure::general(e.to_string()))?;
    let created = parse_json(&answer).map_err(|e| Failure::general(e.0))?;
    let name = created.get("Name").map(|v| v.text().to_owned()).unwrap_or_default();
    cli.out(&format!("{name}\n"))
}

pub fn inspect(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &INSPECT, args)? else { return Ok(()) };
    let inspector = inspect::inspector(parsed.last("format").unwrap_or(""))?;
    inspect::inspect_all(cli, &parsed.args, &inspector, |cli, name| fetch(cli, name).map(Some))
}

fn fetch(cli: &mut Cli, name: &str) -> Result<(Value, Vec<u8>), Failure> {
    let id = trim_id(name)?;
    let api = cli.api()?;
    let raw = api.get_body(&format!("/volumes/{id}"), &Query::new(), 64 << 20)?;
    let mut value = parse_json(&raw).map_err(|e| Failure::general(e.0))?;
    inspect::fill_zeros(&mut value, inspect::VOLUME_ZEROS);
    Ok((value, raw))
}

pub fn ls(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = for_engine(cli, &LS, LS_HELP, args);
    let Some(parsed) = super::parse_command(cli, &spec, args)? else { return Ok(()) };
    let filters = ps::filters(cli, &LS, &parsed.all("filter"))?;
    opts::require_version(cli, parsed.is_set("cluster"), "cluster", "1.42")?;
    let (quiet, cluster) = (parsed.bool("quiet"), parsed.bool("cluster"));
    let api = cli.api()?;
    let body = api.get_body("/volumes", &prune::query(&filters), 64 << 20)?;
    let list = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let mut volumes: Vec<Value> = list.get("Volumes").map(Value::as_list).unwrap_or_default().to_vec();
    let mut fmt = parsed.last("format").unwrap_or("").to_owned();
    if fmt.is_empty() && !cluster {
        fmt = match cli.config.document.get("volumesFormat").and_then(serde_json::Value::as_str) {
            Some(f) if !f.is_empty() && !quiet => f.to_owned(),
            _ => "table".to_owned(),
        };
    } else if cluster {
        volumes.retain(|v| v.get("ClusterVolume").is_some_and(|c| !matches!(c, Value::Nil)));
        fmt = if quiet { "table".to_owned() } else { "table {{.Name}}\t{{.Group}}\t{{.Driver}}\t{{.Availability}}\t{{.Status}}".to_owned() };
    }
    volumes.sort_by(|a, b| opts::natural_cmp(a.get("Name").map(Value::text).unwrap_or(""), b.get("Name").map(Value::text).unwrap_or("")));
    let fmt = volume_format(&fmt, quiet);
    let rows: Vec<Value> = volumes.iter().map(volume_context).collect();
    format::write(cli, &fmt, &volume_header(), &rows)
}

/// `formatter.NewVolumeFormat`.
pub fn volume_format(source: &str, quiet: bool) -> String {
    match source {
        "table" if quiet => "{{.Name}}".to_owned(),
        "table" => "table {{.Driver}}\t{{.Name}}".to_owned(),
        "raw" if quiet => "name: {{.Name}}".to_owned(),
        "raw" => "name: {{.Name}}\\ndriver: {{.Driver}}\\n".to_owned(),
        _ => source.to_owned(),
    }
}

pub fn volume_header() -> Value {
    format::header(&[
        ("ID", "ID"),
        ("Name", "VOLUME NAME"),
        ("Group", "GROUP"),
        ("Driver", "DRIVER"),
        ("Scope", "SCOPE"),
        ("Availability", "AVAILABILITY"),
        ("Mountpoint", "MOUNTPOINT"),
        ("Labels", "LABELS"),
        ("Links", "LINKS"),
        ("Size", "SIZE"),
        ("Status", "STATUS"),
    ])
}

/// `formatter.volumeContext`.
pub fn volume_context(v: &Value) -> Value {
    let text = |key: &str| v.get(key).map(|x| x.text().to_owned()).unwrap_or_default();
    let labels = opts::string_map(v.get("Labels"));
    let usage = v.get("UsageData").filter(|u| !matches!(u, Value::Nil));
    let cluster = v.get("ClusterVolume").filter(|c| !matches!(c, Value::Nil));
    let spec = cluster.and_then(|c| c.get("Spec"));
    let status = match cluster {
        None => "N/A".to_owned(),
        Some(c) => {
            let volume_id = c.get("Info").and_then(|i| i.get("VolumeID")).map(Value::text).unwrap_or("");
            if volume_id.is_empty() {
                "pending creation".to_owned()
            } else {
                match c.get("PublishStatus").map(Value::as_list).unwrap_or_default().len() {
                    0 => "created".to_owned(),
                    1 => "in use (1 node)".to_owned(),
                    n => format!("in use ({n} nodes)"),
                }
            }
        }
    };
    let fields = vec![
        ("Name", Value::Str(text("Name"))),
        ("Driver", Value::Str(text("Driver"))),
        ("Scope", Value::Str(text("Scope"))),
        ("Mountpoint", Value::Str(text("Mountpoint"))),
        ("Labels", Value::Str(opts::joined_labels(&labels))),
        ("Links", Value::Str(usage.map_or("N/A".to_owned(), |u| u.get("RefCount").and_then(Value::as_i64).unwrap_or(0).to_string()))),
        ("Size", Value::Str(usage.map_or("N/A".to_owned(), |u| format::human_size_precision(u.get("Size").and_then(Value::as_i64).unwrap_or(0) as f64, 4)))),
        ("Group", Value::Str(match spec {
            None if cluster.is_none() => "N/A".to_owned(),
            _ => spec.and_then(|s| s.get("Group")).map(|g| g.text().to_owned()).unwrap_or_default(),
        })),
        ("Availability", Value::Str(match spec {
            None if cluster.is_none() => "N/A".to_owned(),
            _ => spec.and_then(|s| s.get("Availability")).map(|g| g.text().to_owned()).unwrap_or_default(),
        })),
        ("Status", Value::Str(status)),
    ];
    format::context("*formatter.volumeContext", fields, vec![("Label", opts::label_method(labels))])
}

pub fn prune(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &PRUNE, args)? else { return Ok(()) };
    let filters = ps::filters_named(cli, &PRUNE, "--filter", &parsed.all("filter"))?;
    opts::require_command_version(cli, "volume prune", "1.25")?;
    opts::require_version(cli, parsed.is_set("all"), "all", "1.42")?;
    let mut filters = prune::with_config(cli, filters);
    let mut warning = UNUSED_WARNING;
    if parsed.bool("all") {
        if filters.iter().any(|(n, _)| n == "all") {
            return Err(Failure::general("conflicting options: cannot specify both --all and --filter all=1"));
        }
        prune::add(&mut filters, "all", "true");
        warning = ALL_WARNING;
    }
    if !parsed.bool("force") && !opts::confirm(cli, warning)? {
        return Ok(());
    }
    let (space, output) = prune::run(cli, prune::Kind::Volume, false, &filters).map_err(Failure::from)?;
    if !output.is_empty() {
        cli.out(&format!("{output}\n"))?;
    }
    cli.out(&prune::total(space))
}

pub fn rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &RM, args)? else { return Ok(()) };
    opts::require_version(cli, parsed.is_set("force"), "force", "1.25")?;
    let force = parsed.bool("force");
    let mut errors = Vec::new();
    for name in &parsed.args {
        match remove(cli, name, force) {
            Ok(()) => cli.out(&format!("{name}\n"))?,
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

fn remove(cli: &mut Cli, name: &str, force: bool) -> Result<(), String> {
    let id = trim_id(name).map_err(|f| f.message)?;
    let mut query = Query::new();
    if force {
        query.push("force", "1");
    }
    let api = cli.api().map_err(|f| f.message)?;
    api.request("DELETE", &format!("/volumes/{id}"), &query, RequestBody::Empty).map(drop).map_err(|e: ApiError| e.message().to_owned())
}

pub fn update(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = for_engine(cli, &UPDATE, "Update a volume (cluster volumes only)\n", args);
    let Some(parsed) = super::parse_command(cli, &spec, args)? else { return Ok(()) };
    opts::require_command_version(cli, "volume update", "1.42")?;
    let (mut volume, _) = fetch(cli, &parsed.args[0])?;
    let Some(Value::Map(_)) = volume.get("ClusterVolume").map(Value::plain).cloned() else {
        return Err(Failure::general("can only update cluster volumes"));
    };
    let cluster = match &mut volume {
        Value::Map(entries) => entries.iter_mut().find(|(k, _)| k == "ClusterVolume").map(|(_, v)| v),
        _ => None,
    };
    let Some(Value::Map(cluster)) = cluster else { return Err(Failure::general("can only update cluster volumes")) };
    let id = cluster.iter().find(|(k, _)| k == "ID").map(|(_, v)| v.text().to_owned()).unwrap_or_default();
    let version = cluster.iter().find(|(k, _)| k == "Version").and_then(|(_, v)| v.get("Index")).and_then(Value::as_i64).unwrap_or(0);
    let mut spec_value = cluster.iter().find(|(k, _)| k == "Spec").map(|(_, v)| v.clone()).unwrap_or(Value::Map(Vec::new()));
    if parsed.is_set("availability")
        && let Value::Map(fields) = &mut spec_value
    {
        let availability = Value::str(parsed.last("availability").unwrap_or("active"));
        match fields.iter_mut().find(|(k, _)| k == "Availability") {
            Some(slot) => slot.1 = availability,
            None => fields.push(("Availability".to_owned(), availability)),
        }
    }
    let body = format!("{{\"Spec\":{}}}", spec_value.to_json());
    let mut query = Query::new();
    query.push("version", version.to_string());
    let api = cli.api()?;
    api.request("PUT", &format!("/volumes/{id}"), &query, RequestBody::Bytes { content_type: "application/json", data: body.as_bytes() })?;
    Ok(())
}
