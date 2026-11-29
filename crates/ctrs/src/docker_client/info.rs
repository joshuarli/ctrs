//! `info` and `system info`: Docker's `cli/command/system/info.go`, with
//! the client section's plugins as `ListPlugins` finds them.

use std::rc::Rc;

use super::api::ApiError;
use super::api::Query;
use super::flags::Spec;
use super::format;
use super::gotype;
use super::gotypes;
use super::opts;
use super::plugins;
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
    let debug = cli.debug_enabled();
    let broken = if debug { plugins::BrokenLinks::Keep } else { plugins::BrokenLinks::Skip };
    let listed = plugins::list(&cli.config.plugins, broken);
    if format.is_empty() {
        return pretty(cli, &context, debug, &listed);
    }
    let template = Template::parse("", &format).map_err(|e| Failure::new(64, format!("template parsing error: {e}")))?;
    let client = client_info(&ClientVersion::new(&context, ""), debug, &listed);
    let placeholder = format.as_bytes().windows(2).any(|w| w[0] == b'.' && w[1].is_ascii_alphabetic());
    let needs_server = format == "{{json .}}" || !placeholder || {
        let sparse = object("system.sparseInfo", vec![("ClientInfo".to_owned(), client.clone()), ("ClientErrors".to_owned(), Value::List(Vec::new()))], None);
        template.execute(&sparse, Options::default()).is_err()
    };
    let mut server = Value::Map(Vec::new());
    let mut server_errors = Vec::new();
    let mut connection_error = None;
    if needs_server {
        cli.api()?;
        match fetch(cli) {
            Ok(info) => server = info,
            Err(InfoError::Connection(message)) => connection_error = Some(message),
            Err(InfoError::Server(message)) => {
                cli.err(&format!("{message}\n"))?;
                server_errors.push(Value::Str(message));
            }
        }
    }
    let data = info_value(gotype::typed(Some(&server), gotypes::SYSTEM_INFO_PTR), server_errors, client);
    let (text, error) = match template.execute(&data, Options::default()) {
        Ok(text) => (text, None),
        Err(e) => (e.partial, Some(e.message)),
    };
    cli.out(&format!("{text}\n"))?;
    match (connection_error, error) {
        (Some(c), Some(e)) => Err(Failure::general(format!("{c}\n{e}"))),
        (Some(m), None) | (None, Some(m)) => Err(Failure::general(m)),
        (None, None) => Ok(()),
    }
}

/// How `SystemInfo` failed: a connection failure, which `info` returns,
/// or an answer it could not use, which it reports and goes on without.
enum InfoError {
    Connection(String),
    Server(String),
}

/// `GET /info`, decoded as the moby client decodes it.
fn fetch(cli: &mut Cli) -> Result<Value, InfoError> {
    let api = cli.api().map_err(|f| InfoError::Connection(f.message))?;
    let mut response = match api.get("/info", &Query::new()) {
        Ok(response) => response,
        Err(e @ (ApiError::Connect(_) | ApiError::Exchange(_) | ApiError::Protocol(_))) => return Err(InfoError::Connection(e.message().to_owned())),
        Err(e @ ApiError::Status { .. }) => return Err(InfoError::Server(e.message().to_owned())),
    };
    let unusable = |e: &dyn std::fmt::Display| InfoError::Server(format!("Error reading remote info: {e}"));
    let body = response.body.read_to_end_limited(64 << 20).map_err(|e| unusable(&e))?;
    parse_json(&body).map_err(|e| unusable(&e.0))
}

fn object(type_name: &str, fields: Vec<(String, Value)>, json: Option<Value>) -> Value {
    Value::Object(Rc::new(Object { type_name: type_name.to_owned(), fields, methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json, display: None, embedded: Vec::new() }))
}

/// The CLI's `*clientInfo`, which embeds its `clientVersion`.
fn client_info(version: &ClientVersion, debug: bool, listed: &[plugins::Plugin]) -> Value {
    let embedded = object("system.clientVersion", version.fields(), None);
    let plugins = Value::List(listed.iter().map(plugin_value).collect());
    let fields = vec![("Debug".to_owned(), Value::Bool(debug)), ("clientVersion".to_owned(), embedded), ("Plugins".to_owned(), plugins.clone()), ("Warnings".to_owned(), Value::NilSlice)];
    let mut json = vec![("Debug".to_owned(), Value::Bool(debug))];
    json.extend(version.json_fields());
    json.push(("Plugins".to_owned(), plugins));
    json.push(("Warnings".to_owned(), Value::Nil));
    Value::Object(Rc::new(Object { type_name: "*system.clientInfo".to_owned(), fields, methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: Some(Value::Map(json)), display: None, embedded: vec![1] }))
}

/// A `manager.Plugin` as templates see it: what `json.Unmarshal` makes of
/// its `MarshalJSON`, the error as its text.
fn plugin_value(plugin: &plugins::Plugin) -> Value {
    let m = &plugin.metadata;
    let mut doc = serde_json::Map::new();
    for (key, text) in [("SchemaVersion", &m.schema_version), ("Vendor", &m.vendor), ("Version", &m.version), ("ShortDescription", &m.short_description), ("URL", &m.url)] {
        doc.insert(key.to_owned(), serde_json::Value::String(text.clone()));
    }
    doc.insert("Hidden".to_owned(), serde_json::Value::Bool(m.hidden));
    doc.insert("Features".to_owned(), m.features.clone());
    doc.insert("Name".to_owned(), serde_json::Value::String(plugin.name.clone()));
    doc.insert("Path".to_owned(), serde_json::Value::String(plugin.path.display().to_string()));
    if let Some(error) = &plugin.error {
        doc.insert("Err".to_owned(), serde_json::Value::String(error.clone()));
    }
    doc.insert("ShadowedPaths".to_owned(), plugin.shadowed.iter().map(|p| serde_json::Value::String(p.display().to_string())).collect());
    let raw = parse_json(serde_json::to_string(&doc).expect("a JSON map serializes").as_bytes()).expect("serde_json writes JSON");
    gotype::typed(Some(&raw), gotypes::PLUGIN)
}

/// `prettyPrintClientInfo`'s plugin lines, and the warnings it prints for
/// the invalid ones.
fn plugin_lines(listed: &[plugins::Plugin]) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut warnings = Vec::new();
    if listed.is_empty() {
        return (out, warnings);
    }
    out.push_str(" Plugins:\n");
    for p in listed {
        match &p.error {
            None => {
                out.push_str(&format!("  {}: {} ({})\n", p.name, p.metadata.short_description, p.metadata.vendor));
                if !p.metadata.version.is_empty() {
                    out.push_str(&format!("    Version:  {}\n", p.metadata.version));
                }
                out.push_str(&format!("    Path:     {}\n", p.path.display()));
            }
            Some(error) => warnings.push(format!("WARNING: Plugin {} is not valid: {error}", opts::go_quote(&p.path.display().to_string()))),
        }
    }
    (out, warnings)
}

/// The CLI's `dockerInfo`: the engine's `*system.Info` embedded, so its
/// fields are the info's own and its JSON is inlined, then the errors and
/// the client section.
fn info_value(server: Value, server_errors: Vec<Value>, client: Value) -> Value {
    let mut json = match &server {
        Value::Go(g) => match g.json_value() {
            Value::Object(o) => match &o.json {
                Some(Value::Map(entries)) => entries.clone(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let errors = if server_errors.is_empty() { Value::NilSlice } else { Value::List(server_errors) };
    if !matches!(errors, Value::NilSlice) {
        json.push(("ServerErrors".to_owned(), errors.clone()));
    }
    json.push(("ClientInfo".to_owned(), client.clone()));
    let fields = vec![("Info".to_owned(), server), ("ServerErrors".to_owned(), errors), ("UserName".to_owned(), Value::str("")), ("ClientInfo".to_owned(), client), ("ClientErrors".to_owned(), Value::NilSlice)];
    Value::Object(Rc::new(Object { type_name: gotypes::TYPES[gotypes::DOCKER_INFO as usize].name.to_owned(), fields, methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: Some(Value::Map(json)), display: None, embedded: vec![0] }))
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
fn pretty(cli: &mut Cli, context: &str, debug: bool, listed: &[plugins::Plugin]) -> Result<(), Failure> {
    cli.api()?;
    let username = cli.config.index_username.clone();
    let (plugin_text, warnings) = plugin_lines(listed);
    cli.out(&format!("Client: {PLATFORM}\n Version:    {}\n Context:    {context}\n Debug Mode: {debug}\n{plugin_text}", env!("CARGO_PKG_VERSION")))?;
    if !warnings.is_empty() {
        cli.err(&format!("{}\n", warnings.join("\n")))?;
    }
    let mut out = "\nServer:\n".to_owned();
    let info = match fetch(cli) {
        Ok(raw) => gotype::typed(Some(&raw), gotypes::SYSTEM_INFO),
        Err(InfoError::Connection(message)) => {
            cli.out(&out)?;
            return Err(Failure::general(message));
        }
        Err(InfoError::Server(message)) => {
            cli.out(&out)?;
            cli.err(&format!("ERROR: {message}\n"))?;
            return Err(Failure::general("errors pretty printing info"));
        }
    };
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
    non_empty(&mut out, " HTTP Proxy:", text(&info, "HTTPProxy"));
    non_empty(&mut out, " HTTPS Proxy:", text(&info, "HTTPSProxy"));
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
    if let Some(registry) = info.get("RegistryConfig").filter(|r| r.truthy()) {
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
    if let Some(firewall) = info.get("FirewallBackend").filter(|f| f.truthy()) {
        line(&mut out, " Firewall Backend:", text(firewall, "Driver"));
        for (k, v) in pairs(firewall, "Info") {
            out.push_str(&format!("  {k}: {v}\n"));
        }
    }
    if let Some(nri) = info.get("NRI").filter(|n| n.truthy()) {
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
