//! `ps` and `container ls`: Docker's `cli/command/container/list.go` and
//! `formatter/container.go`.

use std::rc::Rc;

use super::api::Query;
use super::flags::Spec;
use super::format;
use super::reference::Named;
use super::template::Options;
use super::template::Template;
use super::value::parse_json;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const FLAGS: &[Spec] = &[
    Spec::bool("all", Some('a')),
    Spec::value("filter", Some('f'), "filter"),
    Spec::value("format", None, "string"),
    Spec::value("last", Some('n'), "int"),
    Spec::bool("latest", Some('l')),
    Spec::bool("no-trunc", None),
    Spec::bool("quiet", Some('q')),
    Spec::bool("size", Some('s')),
];

const HELP: &str = "List containers

Aliases:
  {program} container ls, {program} container list, {program} container ps, {program} ps

Options:
  -a, --all             Show all containers (default shows just running)
  -f, --filter filter   Filter output based on conditions provided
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
  -n, --last int        Show n last created containers (includes all
                        states) (default -1)
  -l, --latest          Show the latest created container (includes all
                        states)
      --no-trunc        Don't truncate output
  -q, --quiet           Only display container IDs
  -s, --size            Display total file sizes
";

const PS: CommandSpec = CommandSpec { path: "ps", usage: "ps [OPTIONS]", help: HELP, flags: FLAGS, arity: Arity::None, interspersed: true, older_help: None };
const LS: CommandSpec = CommandSpec { path: "container ls", usage: "container ls [OPTIONS]", help: HELP, flags: FLAGS, arity: Arity::None, interspersed: true, older_help: None };

const DEFAULT_TABLE: &str = "table {{.ID}}\t{{.Image}}\t{{.Command}}\t{{.RunningFor}}\t{{.Status}}\t{{.Ports}}\t{{.Names}}";

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    list(cli, &PS, args)
}

pub fn run_ls(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    list(cli, &LS, args)
}

/// Parses repeated `--filter name=value` options into Docker's filter
/// map, sorted as `json.Marshal` writes it.
pub fn filters(cli: &Cli, spec: &CommandSpec, values: &[&str]) -> Result<Vec<(String, Vec<String>)>, Failure> {
    filters_named(cli, spec, "-f, --filter", values)
}

/// [`filters`] for a filter flag named `display` in errors (`--filter`
/// where the command gives it no shorthand).
pub fn filters_named(cli: &Cli, spec: &CommandSpec, display: &str, values: &[&str]) -> Result<Vec<(String, Vec<String>)>, Failure> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        let Some((name, val)) = value.split_once('=') else {
            let usage = format!("{} {}", cli.program, spec.usage);
            let path = format!("{} {}", cli.program, spec.path);
            return Err(Failure::usage(&format!("invalid argument {} for \"{display}\" flag: bad format of filter (expected name=value)", super::template::go_quote(value)), &usage, &path));
        };
        let (name, val) = (name.trim().to_lowercase(), val.trim().to_owned());
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, vals)) => {
                if !vals.contains(&val) {
                    vals.push(val);
                }
            }
            None => out.push((name, vec![val])),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, vals) in &mut out {
        vals.sort();
    }
    Ok(out)
}

/// The `filters` query value, as `json.Marshal` encodes Docker's filter map.
pub fn filters_json(filters: &[(String, Vec<String>)]) -> String {
    let mut out = String::from("{");
    for (i, (name, vals)) in filters.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        super::value::json_string(&mut out, name, true);
        out.push_str(":{");
        for (j, v) in vals.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            super::value::json_string(&mut out, v, true);
            out.push_str(":true");
        }
        out.push('}');
    }
    out.push('}');
    out
}

fn list(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let filters = filters(cli, spec, &parsed.all("filter"))?;
    let last = match parsed.last("last") {
        Some(v) => super::flags::parse_int(&FLAGS[3], v).map_err(|e| Failure::usage(&e, &format!("{} {}", cli.program, spec.usage), &format!("{} {}", cli.program, spec.path)))?,
        None => -1,
    };
    let (quiet, all, no_trunc) = (parsed.bool("quiet"), parsed.bool("all"), parsed.bool("no-trunc"));
    let size_changed = parsed.is_set("size");
    let mut size = parsed.bool("size");
    let mut format = parsed.last("format").unwrap_or("").to_owned();
    if format.is_empty() {
        format = cli.config.ps_format.clone().unwrap_or_default();
    } else if quiet {
        cli.err("WARNING: Ignoring custom format, because both --format and --quiet are set.\n")?;
    }
    let limit = if parsed.bool("latest") && last == -1 { 1 } else { last };
    if !format.is_empty() {
        let tmpl = Template::parse("", &format).map_err(|e| Failure::general(format!("failed to parse template: {e}")))?;
        let (result, reads_size) = tmpl.reads_field(&container_context(&Value::Map(Vec::new()), false), Options::default(), CONTAINER_CONTEXT, "Size");
        if let Err(e) = result {
            return Err(Failure::general(format!("failed to execute template: {}", e.message)));
        }
        if !quiet && !size && !size_changed && reads_size {
            size = true;
        }
    }
    let mut query = Query::new();
    if all {
        query.push("all", "1");
    }
    if limit > 0 {
        query.push("limit", limit.to_string());
    }
    if size {
        query.push("size", "1");
    }
    if !filters.is_empty() {
        query.push("filters", filters_json(&filters));
    }
    let body = cli.api()?.get_body("/containers/json", &query, 256 << 20)?;
    let containers = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let format = container_format(&format, quiet, size);
    let rows: Vec<Value> = containers.as_list().iter().map(|c| container_context(c, !no_trunc)).collect();
    format::write(cli, &format, &header(), &rows)
}

/// `formatter.NewContainerFormat`.
fn container_format(source: &str, quiet: bool, size: bool) -> String {
    match source {
        "" | "table" => {
            if quiet {
                return "{{.ID}}".to_owned();
            }
            let mut f = DEFAULT_TABLE.to_owned();
            if size {
                f.push_str("\\t{{.Size}}");
            }
            f
        }
        "raw" => {
            if quiet {
                return "container_id: {{.ID}}".to_owned();
            }
            let mut f = "container_id: {{.ID}}\nimage: {{.Image}}\ncommand: {{.Command}}\ncreated_at: {{.CreatedAt}}\nstate: {{- pad .State 1 0}}\nstatus: {{- pad .Status 1 0}}\nnames: {{.Names}}\nlabels: {{- pad .Labels 1 0}}\nports: {{- pad .Ports 1 0}}\n".to_owned();
            if size {
                f.push_str("size: {{.Size}}\\n");
            }
            f
        }
        custom => {
            if quiet { "{{.ID}}".to_owned() } else { custom.to_owned() }
        }
    }
}

fn header() -> Value {
    format::header(&[
        ("ID", "CONTAINER ID"),
        ("Names", "NAMES"),
        ("Image", "IMAGE"),
        ("Command", "COMMAND"),
        ("CreatedAt", "CREATED AT"),
        ("RunningFor", "CREATED"),
        ("Ports", "PORTS"),
        ("State", "STATE"),
        ("Status", "STATUS"),
        ("Size", "SIZE"),
        ("Labels", "LABELS"),
        ("Mounts", "MOUNTS"),
        ("LocalVolumes", "LOCAL VOLUMES"),
        ("Networks", "NETWORKS"),
        ("Platform", "PLATFORM"),
        ("HealthStatus", "HEALTH STATUS"),
    ])
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).map(|x| x.text().to_owned()).unwrap_or_default()
}

fn int(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

const CONTAINER_CONTEXT: &str = "*formatter.ContainerContext";

/// A `ContainerContext` for one container summary.
pub fn container_context(c: &Value, trunc: bool) -> Value {
    let id = text(c, "Id");
    let names: Vec<String> = c.get("Names").map(Value::as_list).unwrap_or_default().iter().map(|n| n.text().to_owned()).collect();
    let labels: Vec<(String, String)> = match c.get("Labels") {
        Some(Value::Map(entries)) => entries.iter().map(|(k, v)| (k.clone(), v.text().to_owned())).collect(),
        _ => Vec::new(),
    };
    let created = int(c, "Created");
    let command = text(c, "Command");
    let mut joined: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    joined.sort();
    let mounts = c.get("Mounts").map(Value::as_list).unwrap_or_default();
    let mount_names: Vec<String> = mounts
        .iter()
        .map(|m| {
            let name = text(m, "Name");
            let name = if name.is_empty() { text(m, "Source") } else { name };
            if trunc { format::ellipsis(&name, 15) } else { name }
        })
        .collect();
    let local_volumes = mounts.iter().filter(|m| text(m, "Driver") == "local").count();
    let networks = match c.get("NetworkSettings").and_then(|n| n.get("Networks")) {
        Some(Value::Map(entries)) => entries.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>().join(","),
        _ => String::new(),
    };
    let size_rw = int(c, "SizeRw") as f64;
    let size_root = int(c, "SizeRootFs");
    let size = if size_root > 0 {
        format!("{} (virtual {})", format::human_size_precision(size_rw, 3), format::human_size_precision(size_root as f64, 3))
    } else {
        format::human_size_precision(size_rw, 3)
    };
    let fields = vec![
        ("ID", Value::str(if trunc { format::truncate_id(&id) } else { id.clone() })),
        ("Names", Value::Str(display_names(&names, trunc))),
        ("Image", Value::Str(image(c, trunc))),
        ("Command", Value::Str(super::template::go_quote(&if trunc { format::ellipsis(&command, 20) } else { command.clone() }))),
        ("CreatedAt", Value::Str(format::local_time(created))),
        ("RunningFor", Value::Str(format::since(created))),
        ("Ports", Value::Str(ports(c.get("Ports").map(Value::as_list).unwrap_or_default()))),
        ("State", Value::str(text(c, "State"))),
        ("Status", Value::str(text(c, "Status"))),
        ("Size", Value::Str(size)),
        ("Labels", Value::Str(joined.join(","))),
        ("Mounts", Value::Str(mount_names.join(","))),
        ("LocalVolumes", Value::Str(local_volumes.to_string())),
        ("Networks", Value::Str(networks)),
        ("Platform", platform(c)),
        ("HealthStatus", Value::Str(health_status(c))),
    ];
    let label: super::value::Method = Rc::new(move |args: &[Value]| {
        let [name] = args else { return Err(format!("wrong number of args for Label: want 1 got {}", args.len())) };
        let Value::Str(name) = name else { return Err(format!("wrong type for value; expected string; got {}", name.type_name())) };
        Ok(Value::str(labels.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).unwrap_or("")))
    });
    format::context(CONTAINER_CONTEXT, fields, vec![("Label", label)])
}

fn display_names(names: &[String], trunc: bool) -> String {
    if trunc {
        for n in names {
            let name = n.strip_prefix('/').unwrap_or(n);
            if !name.contains('/') {
                return name.to_owned();
            }
        }
    }
    names.iter().map(|n| n.strip_prefix('/').unwrap_or(n)).collect::<Vec<_>>().join(",")
}

fn image(c: &Value, trunc: bool) -> String {
    let image = text(c, "Image");
    if image.is_empty() {
        return "<no image>".to_owned();
    }
    if !trunc {
        return image;
    }
    let short = format::truncate_id(&text(c, "ImageID"));
    if short == format::truncate_id(&image) {
        return short;
    }
    let Ok(mut reference) = Named::parse(&image) else { return image };
    reference.digest = None;
    reference.familiar_string()
}

fn platform(c: &Value) -> Value {
    let Some(p) = c.get("ImageManifestDescriptor").and_then(|d| d.get("platform")) else { return Value::Nil };
    let field = |k: &str| p.get(k).map(|v| v.text().to_owned()).unwrap_or_default();
    let (os, arch, variant, os_version) = (field("os"), field("architecture"), field("variant"), field("os.version"));
    let mut display = os.clone();
    if !os_version.is_empty() {
        display.push_str(&format!("({os_version})"));
    }
    display.push('/');
    display.push_str(&arch);
    if !variant.is_empty() {
        display.push('/');
        display.push_str(&variant);
    }
    Value::Object(Rc::new(Object { type_name: "*formatter.Platform".to_owned(), fields: Vec::new(), methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: Some(p.clone()), display: Some(display), embedded: Vec::new() }))
}

fn health_status(c: &Value) -> String {
    let explicit = c.get("Health").map(|h| text(h, "Status")).unwrap_or_default();
    if !explicit.is_empty() {
        return explicit;
    }
    let status = text(c, "Status");
    let Some((_, health)) = status.split_once('(') else { return String::new() };
    let Some(health) = health.strip_suffix(')') else { return String::new() };
    let health = health.strip_prefix("health: ").unwrap_or(health);
    match health {
        "healthy" | "unhealthy" | "starting" => health.to_owned(),
        _ => String::new(),
    }
}

#[derive(Clone)]
struct Port {
    ip: Option<std::net::IpAddr>,
    private: u16,
    public: u16,
    kind: String,
}

fn join_host_port(ip: &std::net::IpAddr, port: &str) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => format!("{v4}:{port}"),
        std::net::IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

/// `formatter.DisplayablePorts`.
pub fn ports(list: &[Value]) -> String {
    let mut ports: Vec<Port> = list
        .iter()
        .map(|p| Port {
            ip: p.get("IP").and_then(|ip| ip.text().parse().ok()),
            private: int(p, "PrivatePort") as u16,
            public: int(p, "PublicPort") as u16,
            kind: text(p, "Type"),
        })
        .collect();
    let ip_rank = |ip: &Option<std::net::IpAddr>| match ip {
        None => (0, Vec::new()),
        Some(std::net::IpAddr::V4(v4)) => (1, v4.octets().to_vec()),
        Some(std::net::IpAddr::V6(v6)) => (2, v6.octets().to_vec()),
    };
    ports.sort_by(|a, b| a.private.cmp(&b.private).then_with(|| ip_rank(&a.ip).cmp(&ip_rank(&b.ip))).then_with(|| a.public.cmp(&b.public)).then_with(|| a.kind.cmp(&b.kind)));
    let mut groups: Vec<(String, u16, u16)> = Vec::new();
    let mut result = Vec::new();
    let mut host_mappings = Vec::new();
    for port in &ports {
        let mut key = port.kind.clone();
        if let Some(ip) = &port.ip {
            if port.public != port.private {
                host_mappings.push(format!("{}->{}/{}", join_host_port(ip, &port.public.to_string()), port.private, port.kind));
                continue;
            }
            key = format!("{ip}/{}", port.kind);
        }
        match groups.iter_mut().find(|(k, _, _)| *k == key) {
            None => groups.push((key, port.private, port.private)),
            Some(group) => {
                if port.private == group.2.wrapping_add(1) {
                    group.2 = port.private;
                    continue;
                }
                result.push(form_group(&group.0, group.1, group.2));
                group.1 = port.private;
                group.2 = port.private;
            }
        }
    }
    for (key, first, last) in &groups {
        result.push(form_group(key, *first, *last));
    }
    result.extend(host_mappings);
    result.join(", ")
}

fn form_group(key: &str, start: u16, last: u16) -> String {
    let parts: Vec<&str> = key.split('/').collect();
    let (ip, kind) = if parts.len() > 1 { (parts[0], parts[1]) } else { ("", parts[0]) };
    let mut group = start.to_string();
    if start != last {
        group = format!("{group}-{last}");
    }
    if !ip.is_empty() {
        let host = match ip.parse::<std::net::IpAddr>() {
            Ok(addr) => join_host_port(&addr, &group),
            Err(_) => format!("{ip}:{group}"),
        };
        group = format!("{host}->{group}");
    }
    format!("{group}/{kind}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(ip: &str, private: i64, public: i64, kind: &str) -> Value {
        let mut entries = vec![("PrivatePort".to_owned(), Value::Int(private)), ("Type".to_owned(), Value::str(kind))];
        if !ip.is_empty() {
            entries.push(("IP".to_owned(), Value::str(ip)));
            entries.push(("PublicPort".to_owned(), Value::Int(public)));
        }
        Value::Map(entries)
    }

    #[test]
    fn ports_group_and_map_as_docker_displays_them() {
        assert_eq!(ports(&[port("", 80, 0, "tcp"), port("", 81, 0, "tcp"), port("", 443, 0, "tcp")]), "80-81/tcp, 443/tcp");
        assert_eq!(ports(&[port("0.0.0.0", 80, 8080, "tcp"), port("::", 80, 8080, "tcp")]), "0.0.0.0:8080->80/tcp, [::]:8080->80/tcp");
        assert_eq!(ports(&[port("0.0.0.0", 80, 80, "tcp"), port("0.0.0.0", 81, 81, "tcp")]), "0.0.0.0:80-81->80-81/tcp");
    }

    #[test]
    fn filters_encode_sorted_and_escaped() {
        let cli_filters = vec![("status".to_owned(), vec!["running".to_owned()]), ("label".to_owned(), vec!["a<b".to_owned()])];
        let mut sorted = cli_filters.clone();
        sorted.sort();
        assert_eq!(filters_json(&sorted), r#"{"label":{"a\u003cb":true},"status":{"running":true}}"#);
    }
}
