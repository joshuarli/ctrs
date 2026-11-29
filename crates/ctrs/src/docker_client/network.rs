//! `network`: Docker's `cli/command/network` (connect, create, disconnect,
//! inspect, ls, prune, rm) and its formatter.

use std::net::IpAddr;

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

const CONNECT_FLAGS: &[Spec] = &[
    Spec::value("alias", None, "strings"),
    Spec::value("driver-opt", None, "strings"),
    Spec::value("gw-priority", None, "int"),
    Spec::value("ip", None, "ip"),
    Spec::value("ip6", None, "ip"),
    Spec::value("link", None, "list"),
    Spec::value("link-local-ip", None, "ipSlice"),
];

const CONNECT: CommandSpec = CommandSpec {
    path: "network connect",
    usage: "network connect [OPTIONS] NETWORK CONTAINER",
    help: "Connect a container to a network

Options:
      --alias strings           Add network-scoped alias for the container
      --driver-opt strings      driver options for the network
      --gw-priority int         Highest gw-priority provides the default
                                gateway. Accepts positive and negative values.
      --ip ip                   IPv4 address (e.g., \"172.30.100.104\")
      --ip6 ip                  IPv6 address (e.g., \"2001:db8::33\")
      --link list               Add link to another container
      --link-local-ip ipSlice   Add a link-local address for the
                                container (default [])
",
    flags: CONNECT_FLAGS,
    arity: Arity::Exactly(2),
    interspersed: true,
    older_help: None,
};

const CREATE_FLAGS: &[Spec] = &[
    Spec::bool("attachable", None),
    Spec::value("aux-address", None, "map"),
    Spec::value("config-from", None, "string"),
    Spec::bool("config-only", None),
    Spec::value("driver", Some('d'), "string"),
    Spec::value("gateway", None, "ipSlice"),
    Spec::bool("ingress", None),
    Spec::bool("internal", None),
    Spec::value("ip-range", None, "ipNetSlice"),
    Spec::value("ipam-driver", None, "string"),
    Spec::value("ipam-opt", None, "map"),
    Spec::bool("ipv4", None),
    Spec::bool("ipv6", None),
    Spec::value("label", None, "list"),
    Spec::value("opt", Some('o'), "map"),
    Spec::value("scope", None, "string"),
    Spec::value("subnet", None, "strings"),
];

const CREATE: CommandSpec = CommandSpec {
    path: "network create",
    usage: "network create [OPTIONS] NETWORK",
    help: "Create a network

Options:
      --attachable            Enable manual container attachment
      --aux-address map       Auxiliary IPv4 or IPv6 addresses used by
                              Network driver (default map[])
      --config-from string    The network from which to copy the configuration
      --config-only           Create a configuration only network
  -d, --driver string         Driver to manage the Network (default \"bridge\")
      --gateway ipSlice       IPv4 or IPv6 Gateway for the master subnet
                              (default [])
      --ingress               Create swarm routing-mesh network
      --internal              Restrict external access to the network
      --ip-range ipNetSlice   Allocate container ip from a sub-range
                              (default [])
      --ipam-driver string    IP Address Management Driver (default \"default\")
      --ipam-opt map          Set IPAM driver specific options (default map[])
      --ipv4                  Enable or disable IPv4 address assignment
                              (default true)
      --ipv6                  Enable or disable IPv6 address assignment
      --label list            Set metadata on a network
  -o, --opt map               Set driver specific options (default map[])
      --scope string          Control the network's scope
      --subnet strings        Subnet in CIDR format that represents a
                              network segment
",
    flags: CREATE_FLAGS,
    arity: Arity::Exactly(1),
    interspersed: true,
    older_help: None,
};

const DISCONNECT: CommandSpec = CommandSpec {
    path: "network disconnect",
    usage: "network disconnect [OPTIONS] NETWORK CONTAINER",
    help: "Disconnect a container from a network

Options:
  -f, --force   Force the container to disconnect from a network
",
    flags: &[Spec::bool("force", Some('f'))],
    arity: Arity::Exactly(2),
    interspersed: true,
    older_help: None,
};

const INSPECT: CommandSpec = CommandSpec {
    path: "network inspect",
    usage: "network inspect [OPTIONS] NETWORK [NETWORK...]",
    help: "Display detailed information on one or more networks

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
  -v, --verbose         Verbose output for diagnostics
",
    flags: &[Spec::value("format", Some('f'), "string"), Spec::bool("verbose", Some('v'))],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: None,
};

const LS: CommandSpec = CommandSpec {
    path: "network ls",
    usage: "network ls [OPTIONS]",
    help: "List networks

Aliases:
  {program} network ls, {program} network list

Options:
  -f, --filter filter   Provide filter values (e.g. \"driver=bridge\")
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
      --no-trunc        Do not truncate the output
  -q, --quiet           Only display network IDs
",
    flags: &[Spec::value("filter", Some('f'), "filter"), Spec::value("format", None, "string"), Spec::bool("no-trunc", None), Spec::bool("quiet", Some('q'))],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

const PRUNE: CommandSpec = CommandSpec {
    path: "network prune",
    usage: "network prune [OPTIONS]",
    help: "Remove all unused networks

Options:
      --filter filter   Provide filter values (e.g. \"until=<timestamp>\")
  -f, --force           Do not prompt for confirmation
",
    flags: &[Spec::value("filter", None, "filter"), Spec::bool("force", Some('f'))],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

const RM: CommandSpec = CommandSpec {
    path: "network rm",
    usage: "network rm NETWORK [NETWORK...]",
    help: "Remove one or more networks

Aliases:
  {program} network rm, {program} network remove

Options:
  -f, --force   Do not error if the network does not exist
",
    flags: &[Spec::bool("force", Some('f'))],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: None,
};

const PRUNE_WARNING: &str = "WARNING! This will remove all custom networks not used by at least one container.\nAre you sure you want to continue?";

const INGRESS_WARNING: &str = "WARNING! Before removing the routing-mesh network, make sure all the nodes in your swarm run the same docker engine version. Otherwise, removal may not be effective and functionality of newly create ingress networks will be impaired.\nAre you sure you want to continue?";

fn json_body(text: &str) -> RequestBody<'_> {
    RequestBody::Bytes { content_type: "application/json", data: text.as_bytes() }
}

fn post(cli: &mut Cli, path: &str, body: &str) -> Result<Vec<u8>, ApiError> {
    let api = cli.api().map_err(|f| ApiError::Connect(f.message))?;
    let mut response = api.request("POST", path, &Query::new(), json_body(body))?;
    response.body.read_to_end_limited(64 << 20).map_err(|e| ApiError::body(&e))
}

/// `trimID`.
fn trim_id(kind: &str, id: &str) -> Result<String, Failure> {
    let id = id.trim();
    if id.is_empty() {
        return Err(Failure::general(format!("invalid {kind} name or ID: value is empty")));
    }
    Ok(id.to_owned())
}

pub fn connect(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &CONNECT, args)? else { return Ok(()) };
    let bad = |cli: &Cli, long: &str, value: &str, e: &str| opts::invalid_flag(cli, &CONNECT, opts::flag(CONNECT_FLAGS, long), value, e);
    let mut ipam = serde_json::Map::new();
    for (long, key) in [("ip", "IPv4Address"), ("ip6", "IPv6Address")] {
        if let Some(v) = parsed.last(long) {
            let ip = opts::parse_ip(v).map_err(|e| bad(cli, long, v, &e))?;
            ipam.insert(key.to_owned(), serde_json::Value::String(unmapped(ip).to_string()));
        }
    }
    let mut link_local = Vec::new();
    for v in parsed.all("link-local-ip") {
        for item in opts::string_slice(&[v]).map_err(|e| bad(cli, "link-local-ip", v, &e))? {
            let ip = item.trim().parse::<IpAddr>().map_err(|_| bad(cli, "link-local-ip", v, &format!("invalid string being converted to IP address: {item}")))?;
            link_local.push(serde_json::Value::String(unmapped(ip).to_string()));
        }
    }
    if !link_local.is_empty() {
        ipam.insert("LinkLocalIPs".to_owned(), serde_json::Value::Array(link_local));
    }
    let mut links = Vec::new();
    for v in parsed.all("link") {
        validate_link(v).map_err(|e| bad(cli, "link", v, &e))?;
        links.push(serde_json::Value::String(v.to_owned()));
    }
    let aliases = opts::string_slice(&parsed.all("alias")).map_err(|e| bad(cli, "alias", parsed.last("alias").unwrap_or(""), &e))?;
    let driver_opts = opts::string_slice(&parsed.all("driver-opt")).map_err(|e| bad(cli, "driver-opt", parsed.last("driver-opt").unwrap_or(""), &e))?;
    let gw_priority = match parsed.last("gw-priority") {
        Some(v) => super::flags::parse_int(opts::flag(CONNECT_FLAGS, "gw-priority"), v).map_err(|e| opts::usage_error(cli, &CONNECT, &e))?,
        None => 0,
    };
    let mut driver_map = serde_json::Map::new();
    for opt in &driver_opts {
        let (k, v) = opt.split_once('=').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((opt.trim(), ""));
        if !opt.contains('=') || k.is_empty() {
            return Err(Failure::general("invalid key/value pair format in driver options"));
        }
        driver_map.insert(k.to_owned(), serde_json::Value::String(v.to_owned()));
    }
    let network = trim_id("network", &parsed.args[0])?;
    let container = trim_id("container", &parsed.args[1])?;
    let body = serde_json::json!({
        "Container": container,
        "EndpointConfig": {
            "IPAMConfig": ipam,
            "Links": if links.is_empty() { serde_json::Value::Null } else { serde_json::Value::Array(links) },
            "Aliases": aliases,
            "DriverOpts": driver_map,
            "GwPriority": gw_priority,
            "NetworkID": "",
            "EndpointID": "",
            "Gateway": "",
            "IPAddress": "",
            "MacAddress": "",
            "IPPrefixLen": 0,
            "IPv6Gateway": "",
            "GlobalIPv6Address": "",
            "GlobalIPv6PrefixLen": 0,
            "DNSNames": null,
        },
    });
    post(cli, &format!("/networks/{network}/connect"), &body.to_string())?;
    Ok(())
}

/// `net.IP` to `netip.Addr` and `Unmap`.
fn unmapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// `opts.ValidateLink`.
fn validate_link(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("empty string specified for links".to_owned());
    }
    let parts: Vec<&str> = value.splitn(3, ':').collect();
    if parts.len() > 2 {
        return Err(format!("bad format for links: {value}"));
    }
    if parts[0].is_empty() {
        return Err(format!("bad format for links: {value}"));
    }
    Ok(())
}

pub fn create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &CREATE, args)? else { return Ok(()) };
    let bad = |cli: &Cli, long: &str, value: &str, e: &str| opts::invalid_flag(cli, &CREATE, opts::flag(CREATE_FLAGS, long), value, e);
    for v in parsed.all("label") {
        opts::validate_label(v).map_err(|e| bad(cli, "label", v, &e))?;
    }
    let subnets = opts::string_slice(&parsed.all("subnet")).map_err(|e| bad(cli, "subnet", parsed.last("subnet").unwrap_or(""), &e))?;
    let mut ranges = Vec::new();
    for v in parsed.all("ip-range") {
        for item in opts::string_slice(&[v]).map_err(|e| bad(cli, "ip-range", v, &e))? {
            let prefix = opts::parse_cidr(item.trim()).ok_or_else(|| bad(cli, "ip-range", v, &format!("invalid string being converted to CIDR: {item}")))?;
            ranges.push(prefix);
        }
    }
    let mut gateways = Vec::new();
    for v in parsed.all("gateway") {
        for item in opts::string_slice(&[v]).map_err(|e| bad(cli, "gateway", v, &e))? {
            let ip = item.trim().parse::<IpAddr>().map_err(|_| bad(cli, "gateway", v, &format!("invalid string being converted to IP address: {item}")))?;
            gateways.push(unmapped(ip));
        }
    }
    let ipv4 = parsed.is_set("ipv4").then(|| parsed.bool("ipv4"));
    let ipv6 = parsed.is_set("ipv6").then(|| parsed.bool("ipv6"));
    let ipam = ipam_config(&subnets, &ranges, &gateways, &opts::kv_map(&parsed.all("aux-address"))).map_err(Failure::general)?;
    let mut body = serde_json::Map::new();
    body.insert("Name".to_owned(), parsed.args[0].clone().into());
    body.insert("Driver".to_owned(), parsed.last("driver").unwrap_or("bridge").into());
    body.insert("Scope".to_owned(), parsed.last("scope").unwrap_or("").into());
    if let Some(v) = ipv4 {
        body.insert("EnableIPv4".to_owned(), v.into());
    }
    if let Some(v) = ipv6 {
        body.insert("EnableIPv6".to_owned(), v.into());
    }
    body.insert(
        "IPAM".to_owned(),
        serde_json::json!({ "Driver": parsed.last("ipam-driver").unwrap_or("default"), "Options": opts::json_map(&opts::kv_map(&parsed.all("ipam-opt"))), "Config": ipam }),
    );
    body.insert("Internal".to_owned(), parsed.bool("internal").into());
    body.insert("Attachable".to_owned(), parsed.bool("attachable").into());
    body.insert("Ingress".to_owned(), parsed.bool("ingress").into());
    body.insert("ConfigOnly".to_owned(), parsed.bool("config-only").into());
    let from = parsed.last("config-from").unwrap_or("");
    body.insert("ConfigFrom".to_owned(), if from.is_empty() { serde_json::Value::Null } else { serde_json::json!({ "Network": from }) });
    body.insert("Options".to_owned(), opts::json_map(&opts::kv_map(&parsed.all("opt"))));
    body.insert("Labels".to_owned(), opts::json_map(&opts::kv_map(&parsed.all("label"))));
    let answer = post(cli, "/networks/create", &serde_json::Value::Object(body).to_string())?;
    let id = parse_json(&answer).ok().and_then(|v| v.get("Id").map(|i| i.text().to_owned())).unwrap_or_default();
    cli.out(&format!("{id}\n"))
}

/// `createIPAMConfig`: one entry per subnet, with its range, gateway and
/// auxiliary addresses.
fn ipam_config(subnets: &[String], ranges: &[(IpAddr, u8)], gateways: &[IpAddr], aux: &[(String, String)]) -> Result<Vec<serde_json::Value>, String> {
    if subnets.len() < ranges.len() || subnets.len() < gateways.len() {
        return Err("every ip-range or gateway must have a corresponding subnet".to_owned());
    }
    struct Entry {
        subnet: String,
        range: Option<String>,
        gateway: Option<IpAddr>,
        aux: Vec<(String, String)>,
    }
    let parse_subnet = |s: &str| opts::parse_cidr(s).ok_or_else(|| format!("invalid subnet: invalid CIDR address: {s}"));
    let mut entries: Vec<Entry> = Vec::new();
    for s in subnets {
        for existing in &entries {
            let (mine, theirs) = (parse_subnet(s)?, parse_subnet(&existing.subnet)?);
            if opts::cidr_contains(mine, theirs.0) || opts::cidr_contains(theirs, mine.0) {
                return Err("multiple overlapping subnet configuration is not supported".to_owned());
            }
        }
        if opts::parse_cidr(s).is_none() {
            return Err(prefix_error(s));
        }
        entries.push(Entry { subnet: s.clone(), range: None, gateway: None, aux: Vec::new() });
    }
    for range in ranges {
        let shown = opts::cidr_network(*range);
        let mut matched = false;
        for entry in &mut entries {
            if !opts::cidr_contains(parse_subnet(&entry.subnet)?, range.0) {
                continue;
            }
            if let Some(existing) = &entry.range {
                return Err(format!("cannot configure multiple ranges ({shown}, {existing}) on the same subnet ({})", entry.subnet));
            }
            entry.range = Some(shown.clone());
            matched = true;
        }
        if !matched {
            return Err(format!("no matching subnet for range {shown}"));
        }
    }
    for gateway in gateways {
        let mut matched = false;
        for entry in &mut entries {
            if !opts::cidr_contains(parse_subnet(&entry.subnet)?, *gateway) {
                continue;
            }
            if let Some(existing) = entry.gateway {
                return Err(format!("cannot configure multiple gateways ({gateway}, {existing}) for the same subnet ({})", entry.subnet));
            }
            entry.gateway = Some(*gateway);
            matched = true;
        }
        if !matched {
            return Err(format!("no matching subnet for gateway {gateway}"));
        }
    }
    for (name, addr) in aux {
        if addr.is_empty() {
            continue;
        }
        let ip: IpAddr = addr.parse().map_err(|_| format!("ParseAddr({}): unable to parse IP", opts::go_quote(addr)))?;
        let mut matched = false;
        for entry in &mut entries {
            if opts::cidr_contains(parse_subnet(&entry.subnet)?, ip) {
                entry.aux.push((name.clone(), ip.to_string()));
                matched = true;
            }
        }
        if !matched {
            return Err(format!("no matching subnet for aux-address {addr}"));
        }
    }
    Ok(entries
        .into_iter()
        .map(|e| {
            let mut m = serde_json::Map::new();
            m.insert("Subnet".to_owned(), e.subnet.into());
            if let Some(r) = e.range {
                m.insert("IPRange".to_owned(), r.into());
            }
            if let Some(g) = e.gateway {
                m.insert("Gateway".to_owned(), g.to_string().into());
            }
            if !e.aux.is_empty() {
                m.insert("AuxiliaryAddresses".to_owned(), opts::json_map(&e.aux));
            }
            serde_json::Value::Object(m)
        })
        .collect())
}

/// `netip.ParsePrefix`'s error.
fn prefix_error(s: &str) -> String {
    let quoted = opts::go_quote(s);
    let Some((addr, bits)) = s.split_once('/') else { return format!("netip.ParsePrefix({quoted}): no '/'") };
    if addr.parse::<IpAddr>().is_err() {
        return format!("netip.ParsePrefix({quoted}): ParseAddr({}): unable to parse IP", opts::go_quote(addr));
    }
    if bits.parse::<u8>().is_err() {
        return format!("netip.ParsePrefix({quoted}): bad bits after slash: {}", opts::go_quote(bits));
    }
    format!("netip.ParsePrefix({quoted}): prefix length out of range")
}

pub fn disconnect(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &DISCONNECT, args)? else { return Ok(()) };
    let network = trim_id("network", &parsed.args[0])?;
    let container = trim_id("container", &parsed.args[1])?;
    let body = serde_json::json!({ "Container": container, "Force": parsed.bool("force") });
    post(cli, &format!("/networks/{network}/disconnect"), &body.to_string())?;
    Ok(())
}

pub fn inspect(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &INSPECT, args)? else { return Ok(()) };
    let inspector = inspect::inspector(parsed.last("format").unwrap_or(""))?;
    let verbose = parsed.bool("verbose");
    inspect::inspect_all(cli, &parsed.args, &inspector, |cli, name| fetch(cli, name, verbose).map(Some))
}

fn fetch(cli: &mut Cli, name: &str, verbose: bool) -> Result<(Value, Vec<u8>), Failure> {
    let id = trim_id("network", name)?;
    let mut query = Query::new();
    if verbose {
        query.push("verbose", "true");
    }
    let api = cli.api()?;
    let raw = api.get_body(&format!("/networks/{id}"), &query, 64 << 20)?;
    let mut value = parse_json(&raw).map_err(|e| Failure::general(e.0))?;
    inspect::fill_zeros(&mut value, inspect::NETWORK_ZEROS);
    Ok((value, raw))
}

pub fn ls(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &LS, args)? else { return Ok(()) };
    let filters = ps::filters(cli, &LS, &parsed.all("filter"))?;
    let quiet = parsed.bool("quiet");
    let api = cli.api()?;
    let body = api.get_body("/networks", &prune::query(&filters), 64 << 20)?;
    let list = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let mut networks: Vec<Value> = list.as_list().to_vec();
    let mut fmt = parsed.last("format").unwrap_or("").to_owned();
    if fmt.is_empty() {
        fmt = match cli.config.document.get("networksFormat").and_then(serde_json::Value::as_str) {
            Some(f) if !f.is_empty() && !quiet => f.to_owned(),
            _ => "table".to_owned(),
        };
    }
    networks.sort_by(|a, b| opts::natural_cmp(a.get("Name").map(Value::text).unwrap_or(""), b.get("Name").map(Value::text).unwrap_or("")));
    let fmt = match fmt.as_str() {
        "table" if quiet => "{{.ID}}".to_owned(),
        "table" => "table {{.ID}}\t{{.Name}}\t{{.Driver}}\t{{.Scope}}".to_owned(),
        "raw" if quiet => "network_id: {{.ID}}".to_owned(),
        "raw" => "network_id: {{.ID}}\\nname: {{.Name}}\\ndriver: {{.Driver}}\\nscope: {{.Scope}}\\n".to_owned(),
        _ => fmt,
    };
    let trunc = !parsed.bool("no-trunc");
    let rows: Vec<Value> = networks.iter().map(|n| network_context(n, trunc)).collect();
    let header = format::header(&[
        ("ID", "NETWORK ID"),
        ("Name", "NAME"),
        ("Driver", "DRIVER"),
        ("Scope", "SCOPE"),
        ("IPv4", "IPV4"),
        ("IPv6", "IPV6"),
        ("Internal", "INTERNAL"),
        ("Labels", "LABELS"),
        ("CreatedAt", "CREATED AT"),
    ]);
    format::write(cli, &fmt, &header, &rows)
}

fn network_context(n: &Value, trunc: bool) -> Value {
    let text = |key: &str| n.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
    let flag = |key: &str| n.get(key).is_some_and(Value::truthy).to_string();
    let id = text("Id");
    let labels = opts::string_map(n.get("Labels"));
    let fields = vec![
        ("ID", Value::Str(if trunc { format::truncate_id(&id) } else { id })),
        ("Name", Value::Str(text("Name"))),
        ("Driver", Value::Str(text("Driver"))),
        ("Scope", Value::Str(text("Scope"))),
        ("IPv4", Value::Str(flag("EnableIPv4"))),
        ("IPv6", Value::Str(flag("EnableIPv6"))),
        ("Internal", Value::Str(flag("Internal"))),
        ("Labels", Value::Str(opts::joined_labels(&labels))),
        ("CreatedAt", Value::Str(opts::go_time_string(&text("Created")))),
    ];
    format::context("*network.networkContext", fields, vec![("Label", opts::label_method(labels))])
}

pub fn prune(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &PRUNE, args)? else { return Ok(()) };
    let filters = ps::filters_named(cli, &PRUNE, "--filter", &parsed.all("filter"))?;
    opts::require_command_version(cli, "network prune", "1.25")?;
    let filters = prune::with_config(cli, filters);
    if !parsed.bool("force") && !opts::confirm(cli, PRUNE_WARNING)? {
        return Ok(());
    }
    let (_, output) = prune::run(cli, prune::Kind::Network, false, &filters).map_err(Failure::from)?;
    if !output.is_empty() {
        cli.out(&format!("{output}\n"))?;
    }
    Ok(())
}

pub fn rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &RM, args)? else { return Ok(()) };
    let force = parsed.bool("force");
    let mut failed = false;
    for name in &parsed.args {
        let ingress = match fetch(cli, name, false) {
            Ok((value, _)) => value.get("Ingress").is_some_and(Value::truthy),
            Err(_) => false,
        };
        if ingress && !opts::confirm(cli, INGRESS_WARNING)? {
            continue;
        }
        match remove(cli, name) {
            Ok(()) => cli.out(&format!("{name}\n"))?,
            Err(e) if force && e.is_not_found() => {}
            Err(e) => {
                cli.err(&format!("{}\n", e.message()))?;
                failed = true;
            }
        }
    }
    if failed { Err(Failure::general("exit status 1")) } else { Ok(()) }
}

fn remove(cli: &mut Cli, name: &str) -> Result<(), ApiError> {
    let id = trim_id("network", name).map_err(|f| ApiError::Status { status: 400, message: f.message })?;
    let api = cli.api().map_err(|f| ApiError::Connect(f.message))?;
    api.request("DELETE", &format!("/networks/{id}"), &Query::new(), RequestBody::Empty)?;
    Ok(())
}
