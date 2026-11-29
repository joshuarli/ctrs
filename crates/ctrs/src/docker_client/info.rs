//! `info` and `system info`: Docker's `cli/command/system/info.go`. The
//! client section lists no plugins until the plugin host lands.

use std::rc::Rc;

use super::api::Query;
use super::flags::Spec;
use super::format;
use super::inspect::fill_present;
use super::inspect::fill_zeros;
use super::inspect::Zero;
use super::template::Options;
use super::template::Template;
use super::value::parse_json;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;
use super::version::ClientVersion;
use super::version::PLATFORM;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const HELP: &str = "Display system-wide information

Aliases:
  {program} system info, {program} info

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
";

const FLAGS: &[Spec] = &[Spec::value("format", Some('f'), "string")];
const INFO: CommandSpec = CommandSpec { path: "info", usage: "info [OPTIONS]", help: HELP, flags: FLAGS, arity: Arity::None, interspersed: true, older_help: None };
const SYSTEM_INFO: CommandSpec = CommandSpec { path: "system info", usage: "system info [OPTIONS]", help: HELP, flags: FLAGS, arity: Arity::None, interspersed: true, older_help: None };

/// `system.Info` fields without `omitempty` an engine may leave out, with
/// their Go zero values.
const ZEROS: &[(&str, Zero)] = &[
    ("ID", Zero::Str),
    ("Containers", Zero::Int),
    ("ContainersRunning", Zero::Int),
    ("ContainersPaused", Zero::Int),
    ("ContainersStopped", Zero::Int),
    ("Images", Zero::Int),
    ("Driver", Zero::Str),
    ("DriverStatus", Zero::List),
    ("Plugins", Zero::Struct),
    ("Plugins.Volume", Zero::List),
    ("Plugins.Network", Zero::List),
    ("Plugins.Authorization", Zero::List),
    ("Plugins.Log", Zero::List),
    ("MemoryLimit", Zero::False),
    ("SwapLimit", Zero::False),
    ("CpuCfsPeriod", Zero::False),
    ("CpuCfsQuota", Zero::False),
    ("CPUShares", Zero::False),
    ("CPUSet", Zero::False),
    ("PidsLimit", Zero::False),
    ("IPv4Forwarding", Zero::False),
    ("Debug", Zero::False),
    ("NFd", Zero::Int),
    ("OomKillDisable", Zero::False),
    ("NGoroutines", Zero::Int),
    ("SystemTime", Zero::Str),
    ("LoggingDriver", Zero::Str),
    ("CgroupDriver", Zero::Str),
    ("NEventsListener", Zero::Int),
    ("KernelVersion", Zero::Str),
    ("OperatingSystem", Zero::Str),
    ("OSVersion", Zero::Str),
    ("OSType", Zero::Str),
    ("Architecture", Zero::Str),
    ("IndexServerAddress", Zero::Str),
    ("RegistryConfig", Zero::Nil),
    ("NCPU", Zero::Int),
    ("MemTotal", Zero::Int),
    ("GenericResources", Zero::List),
    ("DockerRootDir", Zero::Str),
    ("HttpProxy", Zero::Str),
    ("HttpsProxy", Zero::Str),
    ("NoProxy", Zero::Str),
    ("Name", Zero::Str),
    ("Labels", Zero::List),
    ("ExperimentalBuild", Zero::False),
    ("ServerVersion", Zero::Str),
    ("Runtimes", Zero::Map),
    ("DefaultRuntime", Zero::Str),
    ("Swarm", Zero::Struct),
    ("Swarm.NodeID", Zero::Str),
    ("Swarm.NodeAddr", Zero::Str),
    ("Swarm.LocalNodeState", Zero::Str),
    ("Swarm.ControlAvailable", Zero::False),
    ("Swarm.Error", Zero::Str),
    ("Swarm.RemoteManagers", Zero::List),
    ("LiveRestoreEnabled", Zero::False),
    ("Isolation", Zero::Str),
    ("InitBinary", Zero::Str),
    ("ContainerdCommit", Zero::Struct),
    ("ContainerdCommit.ID", Zero::Str),
    ("RuncCommit", Zero::Struct),
    ("RuncCommit.ID", Zero::Str),
    ("InitCommit", Zero::Struct),
    ("InitCommit.ID", Zero::Str),
    ("SecurityOptions", Zero::List),
    ("CDISpecDirs", Zero::List),
    ("Warnings", Zero::List),
];

/// The `omitempty` fields of `system.Info`.
const OMITTED: &[(&str, Zero)] = &[
    ("SystemStatus", Zero::List),
    ("CgroupVersion", Zero::Str),
    ("ProductLicense", Zero::Str),
    ("DefaultAddressPools", Zero::List),
    ("FirewallBackend", Zero::Nil),
    ("DiscoveredDevices", Zero::List),
    ("NRI", Zero::Nil),
    ("Containerd", Zero::Nil),
];

/// Go field names whose JSON names differ.
const GO_NAMES: &[(&str, &str)] = &[("CPUCfsPeriod", "CpuCfsPeriod"), ("CPUCfsQuota", "CpuCfsQuota"), ("HTTPProxy", "HttpProxy"), ("HTTPSProxy", "HttpsProxy")];

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    info(cli, &INFO, args)
}

pub fn run_system(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    info(cli, &SYSTEM_INFO, args)
}

fn info(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let format = match parsed.last("format").unwrap_or("") {
        "json" => "{{json .}}".to_owned(),
        other => other.to_owned(),
    };
    let context = cli.endpoint()?.context.clone();
    let debug = cli.globals.debug;
    if format.is_empty() {
        return pretty(cli, &context, debug);
    }
    let template = Template::parse("", &format).map_err(|e| Failure::new(64, format!("template parsing error: {e}")))?;
    let client = client_info(&ClientVersion::new(&context, ""), debug);
    let placeholder = format.as_bytes().windows(2).any(|w| w[0] == b'.' && w[1].is_ascii_alphabetic());
    let needs_server = format == "{{json .}}" || !placeholder || {
        let sparse = object("system.sparseInfo", vec![("ClientInfo".to_owned(), client.clone()), ("ClientErrors".to_owned(), Value::List(Vec::new()))], None);
        template.execute(&sparse, Options::default()).is_err()
    };
    let mut server = None;
    let mut server_errors = Vec::new();
    let mut connection_error = None;
    if needs_server {
        match cli.api()?.get_body("/info", &Query::new(), 64 << 20) {
            Ok(body) => server = Some(parse_json(&body).map_err(|e| Failure::general(e.0))?),
            Err(super::api::ApiError::Connect(message)) => connection_error = Some(Failure::general(message)),
            Err(e) => {
                let line = format!("{}\n", e.message());
                cli.err(&line)?;
                server_errors.push(Value::str(e.message()));
            }
        }
    }
    let data = info_value(server, server_errors, client);
    let (text, error) = match template.execute(&data, Options::default()) {
        Ok(text) => (text, None),
        Err(e) => (e.partial, Some(Failure::general(e.message))),
    };
    cli.out(&format!("{text}\n"))?;
    match (connection_error, error) {
        (Some(c), Some(e)) => Err(Failure::general(format!("{}\n{}", c.message, e.message))),
        (Some(f), None) | (None, Some(f)) => Err(f),
        (None, None) => Ok(()),
    }
}

fn object(type_name: &str, fields: Vec<(String, Value)>, json: Option<Value>) -> Value {
    Value::Object(Rc::new(Object { type_name: type_name.to_owned(), fields, methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json, display: None }))
}

fn client_info(version: &ClientVersion, debug: bool) -> Value {
    let mut fields = vec![("Debug".to_owned(), Value::Bool(debug))];
    fields.extend(version.fields());
    fields.push(("Plugins".to_owned(), Value::List(Vec::new())));
    fields.push(("Warnings".to_owned(), Value::Nil));
    let mut json = vec![("Debug".to_owned(), Value::Bool(debug))];
    json.extend(version.json_fields());
    json.push(("Plugins".to_owned(), Value::List(Vec::new())));
    json.push(("Warnings".to_owned(), Value::Nil));
    object("*system.clientInfo", fields, Some(Value::Map(json)))
}

fn info_value(server: Option<Value>, server_errors: Vec<Value>, client: Value) -> Value {
    let mut fields = Vec::new();
    let mut json = Vec::new();
    if let Some(mut server) = server {
        fill_present(&mut server, ZEROS);
        fill_zeros(&mut server, OMITTED);
        if let Value::Map(entries) = &server {
            for (k, v) in entries {
                json.push((k.clone(), v.clone()));
                let name = GO_NAMES.iter().find(|(_, j)| j == k).map_or(k.as_str(), |(g, _)| g);
                fields.push((name.to_owned(), v.clone()));
            }
        }
    }
    if !server_errors.is_empty() {
        json.push(("ServerErrors".to_owned(), Value::List(server_errors.clone())));
    }
    fields.push(("ServerErrors".to_owned(), Value::List(server_errors)));
    json.push(("ClientInfo".to_owned(), client.clone()));
    fields.push(("ClientInfo".to_owned(), client));
    fields.push(("ClientErrors".to_owned(), Value::List(Vec::new())));
    object("system.dockerInfo", fields, Some(Value::Map(json)))
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).map(Value::sprint).filter(|s| s != "<nil>" && s != "<no value>").unwrap_or_default()
}

fn pairs(v: &Value, key: &str) -> Vec<(String, String)> {
    v.get(key).map(Value::as_list).unwrap_or_default().iter().map(|p| {
        let items = p.as_list();
        (items.first().map(Value::sprint).unwrap_or_default(), items.get(1).map(Value::sprint).unwrap_or_default())
    }).collect()
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key).map(Value::as_list).unwrap_or_default().iter().map(Value::sprint).collect()
}

/// `prettyPrintInfo`.
fn pretty(cli: &mut Cli, context: &str, debug: bool) -> Result<(), Failure> {
    let username = cli.config.index_username.clone();
    let mut out = format!("Client: {PLATFORM}\n Version:    {}\n Context:    {context}\n Debug Mode: {debug}\n\nServer:\n", env!("CARGO_PKG_VERSION"));
    let response = cli.api()?.get_body("/info", &Query::new(), 64 << 20);
    let info = match response {
        Ok(body) => parse_json(&body).map_err(|e| Failure::general(e.0))?,
        Err(super::api::ApiError::Connect(message)) => {
            cli.out(&out)?;
            return Err(Failure::general(message));
        }
        Err(e) => {
            cli.out(&out)?;
            cli.err(&format!("ERROR: {}\n", e.message()))?;
            return Err(Failure::general("errors pretty printing info"));
        }
    };
    let mut info = info;
    fill_present(&mut info, ZEROS);
    fill_zeros(&mut info, OMITTED);
    let line = |out: &mut String, label: &str, value: String| out.push_str(&format!("{label} {value}\n"));
    let non_empty = |out: &mut String, label: &str, value: String| {
        if !value.is_empty() {
            out.push_str(&format!("{label} {value}\n"));
        }
    };
    line(&mut out, " Containers:", text(&info, "Containers"));
    line(&mut out, "  Running:", text(&info, "ContainersRunning"));
    line(&mut out, "  Paused:", text(&info, "ContainersPaused"));
    line(&mut out, "  Stopped:", text(&info, "ContainersStopped"));
    line(&mut out, " Images:", text(&info, "Images"));
    non_empty(&mut out, " Server Version:", text(&info, "ServerVersion"));
    non_empty(&mut out, " Storage Driver:", text(&info, "Driver"));
    for (k, v) in pairs(&info, "DriverStatus") {
        out.push_str(&format!("  {k}: {v}\n"));
    }
    for (k, v) in pairs(&info, "SystemStatus") {
        out.push_str(&format!(" {k}: {v}\n"));
    }
    non_empty(&mut out, " Logging Driver:", text(&info, "LoggingDriver"));
    non_empty(&mut out, " Cgroup Driver:", text(&info, "CgroupDriver"));
    non_empty(&mut out, " Cgroup Version:", text(&info, "CgroupVersion"));
    let plugins = info.get("Plugins").cloned().unwrap_or(Value::Nil);
    out.push_str(" Plugins:\n");
    line(&mut out, "  Volume:", strings(&plugins, "Volume").join(" "));
    line(&mut out, "  Network:", strings(&plugins, "Network").join(" "));
    let authorization = strings(&plugins, "Authorization");
    if !authorization.is_empty() {
        line(&mut out, "  Authorization:", authorization.join(" "));
    }
    line(&mut out, "  Log:", strings(&plugins, "Log").join(" "));
    let cdi = strings(&info, "CDISpecDirs");
    if !cdi.is_empty() {
        out.push_str(" CDI spec directories:\n");
        for dir in cdi {
            out.push_str(&format!("  {dir}\n"));
        }
    }
    let devices = info.get("DiscoveredDevices").map(Value::as_list).unwrap_or_default();
    if !devices.is_empty() {
        out.push_str(" Discovered Devices:\n");
        for d in devices {
            out.push_str(&format!("  {}: {}\n", text(d, "Source"), text(d, "ID")));
        }
    }
    let swarm = info.get("Swarm").cloned().unwrap_or(Value::Nil);
    let state = text(&swarm, "LocalNodeState");
    line(&mut out, " Swarm:", state.clone());
    if state != "inactive" && state != "locked" {
        line(&mut out, "  NodeID:", text(&swarm, "NodeID"));
        let error = text(&swarm, "Error");
        if !error.is_empty() {
            line(&mut out, "  Error:", error);
        }
        line(&mut out, "  Is Manager:", text(&swarm, "ControlAvailable"));
        line(&mut out, "  Node Address:", text(&swarm, "NodeAddr"));
        let mut managers: Vec<String> = swarm.get("RemoteManagers").map(Value::as_list).unwrap_or_default().iter().map(|m| text(m, "Addr")).collect();
        if !managers.is_empty() {
            managers.sort();
            out.push_str("  Manager Addresses:\n");
            for m in managers {
                out.push_str(&format!("   {m}\n"));
            }
        }
    }
    if let Some(Value::Map(runtimes)) = info.get("Runtimes")
        && !runtimes.is_empty()
    {
        line(&mut out, " Runtimes:", runtimes.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(" "));
        line(&mut out, " Default Runtime:", text(&info, "DefaultRuntime"));
    }
    let os_type = text(&info, "OSType");
    if os_type == "linux" {
        line(&mut out, " Init Binary:", text(&info, "InitBinary"));
        line(&mut out, " containerd version:", info.get("ContainerdCommit").map(|c| text(c, "ID")).unwrap_or_default());
        line(&mut out, " runc version:", info.get("RuncCommit").map(|c| text(c, "ID")).unwrap_or_default());
        line(&mut out, " init version:", info.get("InitCommit").map(|c| text(c, "ID")).unwrap_or_default());
        let options = security_options(&strings(&info, "SecurityOptions"));
        if !options.is_empty() {
            out.push_str(" Security Options:\n");
            for (name, profile) in options {
                out.push_str(&format!("  {name}\n"));
                if let Some(profile) = profile {
                    line(&mut out, "   Profile:", profile);
                }
            }
        }
    }
    if os_type == "windows" {
        line(&mut out, " Default Isolation:", text(&info, "Isolation"));
    }
    non_empty(&mut out, " Kernel Version:", text(&info, "KernelVersion"));
    non_empty(&mut out, " Operating System:", text(&info, "OperatingSystem"));
    non_empty(&mut out, " OSType:", os_type.clone());
    non_empty(&mut out, " Architecture:", text(&info, "Architecture"));
    line(&mut out, " CPUs:", text(&info, "NCPU"));
    line(&mut out, " Total Memory:", format::bytes_size(info.get("MemTotal").and_then(Value::as_i64).unwrap_or(0) as f64));
    non_empty(&mut out, " Name:", text(&info, "Name"));
    non_empty(&mut out, " ID:", text(&info, "ID"));
    line(&mut out, " Docker Root Dir:", text(&info, "DockerRootDir"));
    let server_debug = info.get("Debug").is_some_and(Value::truthy);
    line(&mut out, " Debug Mode:", server_debug.to_string());
    if server_debug || debug {
        line(&mut out, "  File Descriptors:", text(&info, "NFd"));
        line(&mut out, "  Goroutines:", text(&info, "NGoroutines"));
        line(&mut out, "  System Time:", text(&info, "SystemTime"));
        line(&mut out, "  EventsListeners:", text(&info, "NEventsListener"));
    }
    non_empty(&mut out, " HTTP Proxy:", text(&info, "HttpProxy"));
    non_empty(&mut out, " HTTPS Proxy:", text(&info, "HttpsProxy"));
    non_empty(&mut out, " No Proxy:", text(&info, "NoProxy"));
    non_empty(&mut out, " Username:", username.unwrap_or_default());
    let labels = strings(&info, "Labels");
    if !labels.is_empty() {
        out.push_str(" Labels:\n");
        for l in labels {
            out.push_str(&format!("  {l}\n"));
        }
    }
    line(&mut out, " Experimental:", info.get("ExperimentalBuild").is_some_and(Value::truthy).to_string());
    if let Some(registry) = info.get("RegistryConfig").filter(|r| !matches!(r, Value::Nil)) {
        let cidrs = strings(registry, "InsecureRegistryCIDRs");
        let index = match registry.get("IndexConfigs") {
            Some(Value::Map(entries)) => entries.clone(),
            _ => Vec::new(),
        };
        if !cidrs.is_empty() || !index.is_empty() {
            out.push_str(" Insecure Registries:\n");
            for (_, config) in &index {
                if !config.get("Secure").is_some_and(Value::truthy) {
                    out.push_str(&format!("  {}\n", text(config, "Name")));
                }
            }
            for cidr in cidrs {
                out.push_str(&format!("  {cidr}\n"));
            }
        }
        let mirrors = strings(registry, "Mirrors");
        if !mirrors.is_empty() {
            out.push_str(" Registry Mirrors:\n");
            for m in mirrors {
                out.push_str(&format!("  {m}\n"));
            }
        }
    }
    line(&mut out, " Live Restore Enabled:", info.get("LiveRestoreEnabled").is_some_and(Value::truthy).to_string());
    let license = text(&info, "ProductLicense");
    if !license.is_empty() {
        line(&mut out, " Product License:", license);
    }
    let pools = info.get("DefaultAddressPools").map(Value::as_list).unwrap_or_default();
    if !pools.is_empty() {
        out.push_str(" Default Address Pools:\n");
        for p in pools {
            out.push_str(&format!("   Base: {}, Size: {}\n", text(p, "Base"), text(p, "Size")));
        }
    }
    if let Some(firewall) = info.get("FirewallBackend").filter(|f| !matches!(f, Value::Nil)) {
        line(&mut out, " Firewall Backend:", text(firewall, "Driver"));
        for (k, v) in pairs(firewall, "Info") {
            out.push_str(&format!("  {k}: {v}\n"));
        }
    }
    if let Some(nri) = info.get("NRI").filter(|n| !matches!(n, Value::Nil)) {
        out.push_str(" NRI:\n");
        for (k, v) in pairs(nri, "Info") {
            out.push_str(&format!("  {k}: {v}\n"));
        }
    }
    out.push('\n');
    cli.out(&out)?;
    let warnings = strings(&info, "Warnings");
    if !warnings.is_empty() {
        cli.err(&format!("{}\n", warnings.join("\n")))?;
    }
    Ok(())
}

/// moby's `security.DecodeOptions`: `name=seccomp,profile=builtin` entries
/// as `(name, profile)`.
fn security_options(options: &[String]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for option in options {
        if !option.contains('=') {
            out.push((option.clone(), None));
            continue;
        }
        let mut name = String::new();
        let mut profile = None;
        for kv in option.split(',') {
            match kv.split_once('=') {
                Some(("", _)) | None => {}
                Some(("name", v)) => name = v.to_owned(),
                Some(("profile", v)) => profile = Some(v.to_owned()),
                Some(_) => {}
            }
        }
        out.push((name, profile));
    }
    out
}
