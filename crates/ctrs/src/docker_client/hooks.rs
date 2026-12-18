//! Plugin hooks, as Docker CLI 29.10.0 runs them (`cmd/docker`'s
//! `runDocker`, `cli-plugins/manager/hooks.go`, `cli-plugins/hooks`): when
//! hooks are enabled and stdout is a terminal, after a command the client
//! prints the command's error, then asks each plugin whose `config.json`
//! `plugins.NAME.hooks` (or, after an error, `error-hooks`) names the
//! command for a message, and prints the messages on stderr.

use std::process::{Command, Stdio};
use std::rc::Rc;

use serde_json::Value as Json;

use super::flags::{Kind, Parsed, Spec};
use super::log;
use super::plugins;
use super::streams;
use super::template::{Funcs, Options, Template};
use super::units;
use super::value::{Marshal, Missing, Object, Value};
use super::{Cli, Exit, Failure};

/// The plugin subcommand that answers a hook (`metadata.HookSubcommandName`).
const HOOK_SUBCOMMAND: &str = "docker-cli-plugin-hooks";
/// `hooks.maxMessages`.
const MAX_MESSAGES: usize = 10;
const WHATS_NEXT: &str = "\n\x1b[1mWhat's next:\x1b[0m\n";

/// The command a run invoked, which the hooks are matched against.
#[derive(Clone, Debug)]
pub enum Invoked {
    /// A command of this client: its path without the program (`ps`,
    /// `image ls`), its flags and Docker's help for them, what its flags
    /// parsed to once they did, and the values it gave flags as it began
    /// to run.
    Command { path: String, specs: &'static [Spec], help: &'static str, parsed: Option<Parsed>, set: Vec<(&'static str, String)> },
    /// A plugin, with the arguments after the global options, its name
    /// first.
    Plugin { args: Vec<String> },
}

/// `HooksEnabled`: `DOCKER_CLI_HOOKS`, else `DOCKER_CLI_HINTS`, else
/// `config.json`'s `features.hooks`, each read as `strconv.ParseBool`
/// reads it; off otherwise.
fn enabled(cli: &Cli) -> bool {
    for name in ["DOCKER_CLI_HOOKS", "DOCKER_CLI_HINTS"] {
        if let Some(value) = cli.env.get(name) {
            return plugins::parse_bool(value).unwrap_or(false);
        }
    }
    match cli.config.document.get("features").and_then(|f| f.get("hooks")).and_then(Json::as_str) {
        Some(value) => plugins::parse_bool(value).unwrap_or(false),
        None => false,
    }
}

/// What `runDocker` does after the command: with hooks enabled and stdout a
/// terminal, the command's error printed first, then the hooks' messages.
/// The error then leaves nothing more to print.
pub fn after(cli: &mut Cli, result: Result<(), Failure>) -> Result<(), Failure> {
    let Some(invoked) = cli.invoked.take() else { return result };
    if !streams::STDOUT.is_terminal() || !enabled(cli) || matches!(&result, Err(Failure { exit: Exit::Abort(_), .. })) {
        return result;
    }
    let (error, result) = match result {
        Ok(()) => (String::new(), Ok(())),
        Err(failure) if failure.message.is_empty() => {
            let code = match failure.exit {
                Exit::Code(code) | Exit::Abort(code) => i32::from(code),
                Exit::Signal(signal) => 128 + signal,
            };
            (format!("exited with code {code}"), Err(failure))
        }
        Err(failure) => {
            if !matches!(failure.exit, Exit::Signal(_)) {
                let _ = cli.err(&format!("{}\n", failure.message));
            }
            let error = failure.message.clone();
            (error, Err(Failure { message: String::new(), ..failure }))
        }
    };
    let messages = collect(cli, &invoked, &error);
    print(cli, &invoked, &messages);
    result
}

/// `invokeAndCollectHooks`: each configured plugin whose hooks match, in
/// the order of `config.json`'s `plugins` (Go ranges over its map).
fn collect(cli: &Cli, invoked: &Invoked, error: &str) -> Vec<(i64, String)> {
    let Some(Json::Object(configured)) = cli.config.document.get("plugins") else { return Vec::new() };
    let command = match invoked {
        Invoked::Command { path, .. } => path.clone(),
        Invoked::Plugin { args } => args.join(" "),
    };
    let broken = if cli.debug_enabled() { plugins::BrokenLinks::Keep } else { plugins::BrokenLinks::Skip };
    let mut collected = Vec::new();
    for (name, settings) in configured {
        let setting = |key: &str| settings.get(key).and_then(Json::as_str).unwrap_or("");
        let Some(matched) = matching(setting("hooks"), &command).or_else(|| (!error.is_empty()).then(|| matching(setting("error-hooks"), &command)).flatten()) else { continue };
        let Some(plugin) = plugins::get(&cli.config.plugins, name, broken) else {
            log::debug("Plugin hook invocation failed", &[("error", &format!("Error: No such CLI plugin: {name}")), ("plugin", name)]);
            continue;
        };
        match ask(&plugin, &matched, &flags(invoked), error) {
            Ok(Some(message)) => collected.push(message),
            Ok(None) => {}
            Err(e) => log::debug("Plugin hook invocation failed", &[("error", &e), ("plugin", name)]),
        }
    }
    collected
}

/// `matchHookConfig`: the first configured command whose words begin the
/// invoked command's.
fn matching(configured: &str, command: &str) -> Option<String> {
    if configured.is_empty() {
        return None;
    }
    let words: Vec<&str> = command.split(' ').collect();
    configured.split(',').find(|hook| {
        let hook_words: Vec<&str> = hook.split(' ').collect();
        hook_words.len() <= words.len() && hook_words.iter().zip(&words).all(|(a, b)| a == b)
    }).map(str::to_owned)
}

/// The request's `Flags`: `getCommandFlags`, the flags given, a boolean's
/// value and an empty string for any other; or `getNaiveFlags` for a
/// plugin, every argument that begins with a dash.
fn flags(invoked: &Invoked) -> serde_json::Map<String, Json> {
    let mut out = serde_json::Map::new();
    match invoked {
        Invoked::Command { specs, parsed, .. } => {
            for (name, value) in parsed.as_ref().map_or(&[][..], |p| p.flags.as_slice()) {
                let boolean = specs.iter().any(|s| s.long == *name && matches!(s.kind, Kind::Bool));
                out.insert((*name).to_owned(), Json::String(if boolean { value.clone() } else { String::new() }));
            }
        }
        Invoked::Plugin { args } => {
            for arg in args {
                if let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) {
                    out.insert(name.to_owned(), Json::String(String::new()));
                }
            }
        }
    }
    out
}

/// `Plugin.RunHook` and the checks of its answer: the message's type and
/// template, `None` for an empty template. The request is `json.Marshal`'s
/// of `hooks.Request`: fields in order, empty ones left out, keys sorted,
/// `<`, `>` and `&` escaped.
fn ask(plugin: &plugins::Plugin, matched: &str, flags: &serde_json::Map<String, Json>, error: &str) -> Result<Option<(i64, String)>, String> {
    let text = |t: &str| Value::Str(t.to_owned()).marshal_any();
    let mut members = Vec::new();
    if !matched.is_empty() {
        members.push(format!("\"RootCmd\":{}", text(matched)));
    }
    let map = Value::Map(flags.iter().map(|(k, v)| (k.clone(), Value::Str(v.as_str().unwrap_or("").to_owned()))).collect());
    members.push(format!("\"Flags\":{}", map.marshal_any()));
    if !error.is_empty() {
        members.push(format!("\"CommandError\":{}", text(error)));
    }
    let body = format!("{{{}}}", members.join(","));
    let client = plugins::reentry_executable().map_err(|e| e.to_string())?;
    let out = Command::new(&plugin.path).arg(&plugin.name).arg(HOOK_SUBCOMMAND).arg(body).env(plugins::REEXEC_ENV, client).stdin(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| format!("fork/exec {}: {}", plugin.path.display(), super::errno_text(&e)))?;
    if !out.status.success() {
        return Err(format!("plugin hook subcommand exited unsuccessfully: {}", plugins::exit_text(out.status)));
    }
    let answer: Json = serde_json::from_slice(&out.stdout).map_err(|e| format!("failed to unmarshal hook response ({:?}): {e}", String::from_utf8_lossy(&out.stdout)))?;
    let field = |name: &str| answer.as_object().and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()));
    let kind = match field("Type") {
        None | Some(Json::Null) => 0,
        Some(Json::Number(n)) => n.as_i64().ok_or_else(|| format!("failed to unmarshal hook response ({:?}): json: cannot unmarshal number {n} into Go struct field Response.Type of type hooks.ResponseType", String::from_utf8_lossy(&out.stdout)))?,
        Some(other) => return Err(format!("failed to unmarshal hook response ({:?}): json: cannot unmarshal {} into Go struct field Response.Type of type hooks.ResponseType", String::from_utf8_lossy(&out.stdout), json_kind(&other))),
    };
    let template = match field("Template") {
        None | Some(Json::Null) => String::new(),
        Some(Json::String(t)) => t,
        Some(other) => return Err(format!("failed to unmarshal hook response ({:?}): json: cannot unmarshal {} into Go struct field Response.Template of type string", String::from_utf8_lossy(&out.stdout), json_kind(&other))),
    };
    if kind != 0 && kind != 1 {
        return Err(format!("unexpected hook response type: {kind}"));
    }
    Ok((!template.is_empty()).then_some((kind, template)))
}

fn json_kind(v: &Json) -> &'static str {
    match v {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// `hooks.PrintMessages`: the generic messages, then the next steps under
/// `What's next:`, each line of the latter indented.
fn print(cli: &mut Cli, invoked: &Invoked, messages: &[(i64, String)]) {
    let mut generic = Vec::new();
    let mut next = Vec::new();
    for (kind, template) in messages {
        match evaluate(template, invoked) {
            Ok(lines) => if *kind == 1 { generic.extend(lines) } else { next.extend(lines) },
            Err(e) => log::debug("Failed to evaluate hook template", &[("error", &e)]),
        }
    }
    let mut out = String::new();
    for (lines, header, prefix) in [(&generic, "\n", ""), (&next, WHATS_NEXT, "    ")] {
        if lines.is_empty() {
            continue;
        }
        out.push_str(header);
        for line in lines {
            out.push_str(prefix);
            out.push_str(line);
            out.push('\n');
        }
    }
    if !out.is_empty() {
        let _ = cli.err(&out);
    }
}

/// `hooks.ParseTemplate`: the template run when it holds an action, at
/// most ten lines, none when every line is blank.
fn evaluate(template: &str, invoked: &Invoked) -> Result<Vec<String>, String> {
    let out = if template.contains("{{") {
        let parsed = Template::parse_hook(template)?;
        let name = command_name(invoked);
        let info = Value::Object(Rc::new(Object {
            type_name: "hooks.commandInfo".to_owned(),
            fields: Vec::new(),
            methods: vec![("Name".to_owned(), Rc::new(move |_: &[Value]| Ok(Value::Str(name.clone()))))],
            missing: Missing::Error,
            marshal: Marshal::Fields,
            json: None,
            display: None,
            embedded: Vec::new(),
        }));
        let funcs = |function: &str, args: &[Value]| hook_function(invoked, function, args);
        parsed.execute(&info, Options { missing_key_error: false, funcs: Funcs::Hooks(&funcs) }).map_err(|e| e.message)?
    } else {
        template.to_owned()
    };
    let newlines = out.matches('\n').count();
    if newlines > MAX_MESSAGES {
        return Err(format!("hook template contains too many messages ({newlines}): maximum is {MAX_MESSAGES}"));
    }
    let lines: Vec<String> = out.splitn(MAX_MESSAGES, '\n').map(str::to_owned).collect();
    if lines.iter().all(|line| line.trim().is_empty()) {
        return Ok(Vec::new());
    }
    Ok(lines)
}

/// cobra's `Name` of the command the hooks see: a command's last word, the
/// root command's for a plugin, which no command of the client matches.
fn command_name(invoked: &Invoked) -> String {
    match invoked {
        Invoked::Command { path, .. } => path.rsplit(' ').next().unwrap_or("").to_owned(),
        Invoked::Plugin { .. } => "docker".to_owned(),
    }
}

/// pflag's `Value.String` for a flag of `type_name` the command held
/// `values` for, rendered as the Docker type that type name is: the
/// aggregate a repeated flag is, and the units, durations and addresses
/// Docker's option types render (`opts.ListOpts`, `opts.MemBytes`,
/// `opts.NanoCPUs`, pflag's slices and maps). `None` for a type this client
/// has no rendering for, which reads as the last value given.
fn value_string(type_name: &str, values: &[&str]) -> Option<String> {
    match type_name {
        "string" => values.last().map(|v| (*v).to_owned()),
        "list" => Some(format!("[{}]", values.join(" "))),
        "strings" | "stringSlice" | "stringArray" => {
            let fields: Vec<String> = values.iter().flat_map(|v| super::opts::csv_record(v).unwrap_or_else(|_| vec![(*v).to_owned()])).collect();
            Some(format!("[{}]", write_csv(&fields)))
        }
        "stringToString" => Some(string_to_string(values)),
        "filter" => Some(filter_json(values)),
        "map" => Some(map_value(values)),
        "int" => Some(units::parse_int(values.last()?, 64).ok()?.to_string()),
        "uint" => Some(units::parse_uint(values.last()?, 64).ok()?.to_string()),
        "uint16" => Some(units::parse_uint(values.last()?, 16).ok()?.to_string()),
        // `opts.MemSwapBytes` is `-1` for unlimited, which `MemBytes` renders
        // as the size of -1 bytes.
        "bytes" => Some(match units::ram_in_bytes(values.last()?) {
            Ok(bytes) => bytes_size(bytes),
            Err(_) if *values.last()? == "-1" => bytes_size(-1),
            Err(_) => return None,
        }),
        "duration" => Some(units::duration_string(units::parse_duration(values.last()?).ok()?)),
        "decimal" => Some(nano_cpus_string(units::nano_cpus(values.last()?).ok()?)),
        "ip" => Some(ip_string(values.last()?)?),
        "ipSlice" => {
            let fields = ip_slice(values)?;
            Some(format!("[{}]", write_csv(&fields)))
        }
        "ipNetSlice" => {
            let fields = ip_net_slice(values)?;
            Some(format!("[{}]", write_csv(&fields)))
        }
        "mount" => {
            let cwd = std::env::current_dir().unwrap_or_default();
            let mut mounts = Vec::new();
            for value in values {
                let mount = super::commands::copts::mount(value, &cwd).ok()?;
                let field = |name: &str| mount.get(name).and_then(Json::as_str).unwrap_or("").to_owned();
                mounts.push(format!("{} {} {}", field("Type"), field("Source"), field("Target")));
            }
            Some(mounts.join(", "))
        }
        "ulimit" => {
            let mut ulimits: Vec<String> = values.iter().map(|v| super::commands::copts::ulimit(v).ok().map(|(name, soft, hard)| format!("{name}={soft}:{hard}"))).collect::<Option<_>>()?;
            ulimits.sort();
            Some(format!("[{}]", ulimits.join(" ")))
        }
        "umask" => {
            let mask = super::commands::copts::umask(values.last()?).ok()?;
            let octal = format!("{mask:o}");
            Some(format!("0{octal:0>3}"))
        }
        "gpu" => {
            let requests: Vec<String> = values.iter().map(|v| gpu_request(v)).collect::<Option<_>>()?;
            Some(requests.join(", "))
        }
        // `opts.NetworkOpt.String` renders nothing whatever was given.
        "network" => Some(String::new()),
        _ => None,
    }
}

/// Go's `encoding/csv` `Writer` of one record, its newline left off.
fn write_csv(fields: &[String]) -> String {
    let quoted = |field: &String| field.contains([',', '"', '\r', '\n']) || field.starts_with(char::is_whitespace);
    fields.iter().map(|f| if quoted(f) { format!("\"{}\"", f.replace('"', "\"\"")) } else { f.clone() }).collect::<Vec<_>>().join(",")
}

/// pflag's `stringToString`: `[a=b,c=d]`, keys sorted, records as CSV.
fn string_to_string(values: &[&str]) -> String {
    let mut pairs = std::collections::BTreeMap::new();
    for value in values {
        let record = if value.matches('=').count() == 1 { vec![value.trim_matches('"').to_owned()] } else { super::opts::csv_record(value).unwrap_or_else(|_| vec![(*value).to_owned()]) };
        for pair in record {
            if let Some((key, val)) = pair.split_once('=') {
                pairs.insert(key.to_owned(), val.to_owned());
            }
        }
    }
    let records: Vec<String> = pairs.iter().map(|(key, val)| format!("{key}={val}")).collect();
    format!("[{}]", write_csv(&records))
}

/// `opts.MapOpts`: Go's `%v` of the map the values built, keys sorted.
fn map_value(values: &[&str]) -> String {
    let mut map = std::collections::BTreeMap::new();
    for value in values {
        let (key, val) = value.split_once('=').unwrap_or((value, ""));
        map.insert(key.to_owned(), val.to_owned());
    }
    let entries: Vec<String> = map.iter().map(|(key, val)| format!("{key}:{val}")).collect();
    format!("map[{}]", entries.join(" "))
}

/// `opts.FilterOpt`: `json.Marshal`'s of the filters given, keys sorted, and
/// nothing at all for none.
fn filter_json(values: &[&str]) -> String {
    let mut filters: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = std::collections::BTreeMap::new();
    for value in values {
        let Some((name, val)) = value.split_once('=') else { continue };
        filters.entry(name.trim().to_ascii_lowercase()).or_default().insert(val.trim().to_owned());
    }
    if filters.is_empty() {
        return String::new();
    }
    let sets: Vec<String> = filters
        .iter()
        .map(|(name, set)| {
            let members: Vec<String> = set.iter().map(|val| format!("{}:true", Value::Str(val.clone()).marshal_any())).collect();
            format!("{}:{{{}}}", Value::Str(name.clone()).marshal_any(), members.join(","))
        })
        .collect();
    format!("{{{}}}", sets.join(","))
}

/// go-units' `BytesSize`, which `opts.MemBytes.String` gives: the size in
/// its binary unit at four significant digits.
fn bytes_size(bytes: i64) -> String {
    const UNITS: [&str; 9] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB", "YiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{}{}", super::value::format_g_precision(size, 4), UNITS[unit])
}

/// `opts.NanoCPUs.String`: `big.Rat.FloatString(3)` of the CPUs, nothing at
/// zero.
fn nano_cpus_string(nanos: i64) -> String {
    if nanos == 0 {
        return String::new();
    }
    let sign = if nanos < 0 { "-" } else { "" };
    let thousandths = (nanos.unsigned_abs() + 500_000) / 1_000_000;
    format!("{sign}{}.{:03}", thousandths / 1000, thousandths % 1000)
}

/// `net.IP.String`.
fn ip_string(text: &str) -> Option<String> {
    match text.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V6(v6) => Some(v6.to_ipv4_mapped().map_or_else(|| v6.to_string(), |v4| v4.to_string())),
        std::net::IpAddr::V4(v4) => Some(v4.to_string()),
    }
}

/// pflag's `ipSliceValue.String`.
fn ip_slice(values: &[&str]) -> Option<Vec<String>> {
    let mut ips = Vec::new();
    for value in values {
        for field in super::opts::csv_record(value).ok()? {
            ips.push(ip_string(field.trim())?);
        }
    }
    Some(ips)
}

/// pflag's `ipNetSliceValue.String`: `net.ParseCIDR`'s network, its host
/// bits cleared.
fn ip_net_slice(values: &[&str]) -> Option<Vec<String>> {
    let mut nets = Vec::new();
    for value in values {
        for field in super::opts::csv_record(value).ok()? {
            let (addr, bits) = field.trim().split_once('/')?;
            let bits: u32 = bits.parse().ok()?;
            let masked = match addr.parse::<std::net::IpAddr>().ok()? {
                std::net::IpAddr::V4(v4) => {
                    if bits > 32 {
                        return None;
                    }
                    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                    std::net::IpAddr::V4(std::net::Ipv4Addr::from(u32::from(v4) & mask)).to_string()
                }
                std::net::IpAddr::V6(v6) => {
                    if bits > 128 {
                        return None;
                    }
                    let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
                    let masked = std::net::Ipv6Addr::from(u128::from(v6) & mask);
                    masked.to_ipv4_mapped().map_or_else(|| masked.to_string(), |v4| v4.to_string())
                }
            };
            nets.push(format!("{masked}/{bits}"));
        }
    }
    Some(nets)
}

/// `opts.GpuOpts.String`: Go's `%v` of each `container.DeviceRequest`.
fn gpu_request(value: &str) -> Option<String> {
    let request = super::commands::copts::gpu_request(value).ok()?;
    let count = request.get("Count").and_then(Json::as_i64).unwrap_or(0);
    let driver = request.get("Driver").and_then(Json::as_str).unwrap_or("");
    let list = |name: &str| -> Vec<String> { request.get(name).and_then(Json::as_array).map(|items| items.iter().map(|item| match item {
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }).collect()).unwrap_or_default() };
    let device_ids = format!("[{}]", list("DeviceIDs").join(" "));
    let capabilities: Vec<String> = request
        .get("Capabilities")
        .and_then(Json::as_array)
        .map(|sets| sets.iter().map(|set| format!("[{}]", set.as_array().map(|items| items.iter().filter_map(Json::as_str).collect::<Vec<_>>().join(" ")).unwrap_or_default())).collect())
        .unwrap_or_default();
    let options: Vec<String> = request
        .get("Options")
        .and_then(Json::as_object)
        .map(|map| map.iter().map(|(key, val)| format!("{key}:{}", val.as_str().unwrap_or(""))).collect())
        .unwrap_or_default();
    Some(format!("{{{} {count} {device_ids} [{}] map[{}]}}", driver, capabilities.join(" "), options.join(" ")))
}

/// What pflag's `Value.String` gives for a flag of `type_name` left at a
/// default Docker's help does not print, which pflag reads as a zero value.
fn zero_value(type_name: &str) -> &'static str {
    match type_name {
        "strings" | "stringSlice" | "stringArray" | "stringToString" | "ipSlice" | "ipNetSlice" | "ulimit" | "weight-device" | "throttled-device" => "[]",
        "int" | "uint" | "int64" | "uint16" | "uint64" | "bytes" => "0",
        "duration" => "0s",
        "map" => "map[]",
        "ip" | "umask" => "<nil>",
        _ => "",
    }
}

/// The default Docker's help prints for `--long`: pflag's `(default X)`
/// at the end of the flag's description, which a string flag quotes and a
/// boolean flag prints only as `true`.
fn help_default(help: &str, long: &str, string_flag: bool) -> Option<String> {
    let mut lines = help.lines().skip_while(|line| flag_name(line) != Some(long));
    let first = lines.next()?;
    let mut text = first.trim().to_owned();
    for line in lines.take_while(|line| flag_name(line).is_none() && line.starts_with("       ")) {
        text.push(' ');
        text.push_str(line.trim());
    }
    let value = text.strip_suffix(')')?.rsplit_once("(default ")?.1;
    if !string_flag {
        return Some(value.to_owned());
    }
    let quoted = value.strip_prefix('"')?.strip_suffix('"')?;
    Some(quoted.replace("\\\"", "\"").replace("\\\\", "\\"))
}

/// The long name of the flag a help line begins, if it begins one: pflag
/// indents `-s, --name` by two spaces and `--name` by six.
fn flag_name(line: &str) -> Option<&str> {
    let rest = match line.strip_prefix("  -") {
        Some(short) if !short.starts_with('-') => short.get(1..)?.strip_prefix(", --")?,
        _ => line.strip_prefix("      --")?,
    };
    rest.split([' ', '=']).next()
}

/// The hook functions of `ParseTemplate`: `command`, and `flagValue` and
/// `argValue` (also as `flag` and `arg` with a first argument they ignore)
/// over the command's flags and arguments.
fn hook_function(invoked: &Invoked, function: &str, args: &[Value]) -> Result<Value, String> {
    let parse_error = "failed to parse hook template";
    match function {
        "command" => Ok(Value::Str(command_name(invoked))),
        "flagValue" | "flag" => {
            let name = args.last().map(Value::sprint).unwrap_or_default();
            let Invoked::Command { specs, help, parsed, set, .. } = invoked else { return Err(format!("{parse_error}: flagValue: no flags found")) };
            if name == "help" {
                return Ok(Value::Str(parsed.as_ref().is_some_and(|p| p.help).to_string()));
            }
            let Some(spec) = specs.iter().find(|s| s.long == name) else { return Err(format!("{parse_error}: flagValue: no flags found")) };
            if let Some((_, value)) = set.iter().find(|(long, _)| *long == name) {
                return Ok(Value::Str(value.clone()));
            }
            let given = parsed.as_ref().map(|p| p.all(&name)).unwrap_or_default();
            if !given.is_empty() {
                return Ok(Value::Str(match &spec.kind {
                    Kind::Bool => given.last().map_or_else(|| "false".to_owned(), |v| (*v).to_owned()),
                    Kind::Value(type_name) => value_string(type_name, &given).unwrap_or_else(|| given.last().map_or_else(String::new, |v| (*v).to_owned())),
                }));
            }
            let default = || help_default(help, &name, spec.kind == Kind::Value("string"));
            Ok(Value::Str(match &spec.kind {
                Kind::Bool => default().filter(|d| d == "true").unwrap_or_else(|| "false".to_owned()),
                Kind::Value(type_name) => default().unwrap_or_else(|| zero_value(type_name).to_owned()),
            }))
        }
        _ => {
            let n = args.last().and_then(Value::as_i64).unwrap_or(0);
            let positional = match invoked {
                Invoked::Command { parsed, .. } => parsed.as_ref().map(|p| p.args.clone()).unwrap_or_default(),
                Invoked::Plugin { args } => args.clone(),
            };
            match usize::try_from(n).ok().and_then(|i| positional.get(i)) {
                Some(value) => Ok(Value::Str(value.clone())),
                None => Err(format!("{parse_error}: arg: {n}th argument not set")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELP: &str = "List things

Options:
  -a, --all             Show all containers (default shows just running)
      --driver string   Driver to manage the
                        network (default \"bridge\")
  -n, --last int        Show n last created containers (includes all
                        states) (default -1)
      --human           Print sizes and dates in human readable format
                        (default true)
      --format string   Format output:
                        'table':   with column headers (default)
";

    #[test]
    fn help_defaults_are_pflags_default_suffix() {
        assert_eq!(help_default(HELP, "driver", true).as_deref(), Some("bridge"), "a string default is unquoted, across a wrapped line");
        assert_eq!(help_default(HELP, "last", false).as_deref(), Some("-1"));
        assert_eq!(help_default(HELP, "human", false).as_deref(), Some("true"));
        assert_eq!(help_default(HELP, "format", true), None, "a description's own (default) is no default");
        assert_eq!(help_default(HELP, "all", false).as_deref(), Some("shows just running"), "prose is read as text; flagValue keeps only true for a boolean");
        assert_eq!(help_default(HELP, "nosuch", false), None);
    }

    /// The flags other commands give the types `run` and `create` do not.
    const OTHERS: &[Spec] = &[
        Spec::value("filter", Some('f'), "filter"),
        Spec::value("platform", None, "strings"),
        Spec::value("docker", None, "stringToString"),
        Spec::value("gateway", None, "ipSlice"),
        Spec::value("ip-range", None, "ipNetSlice"),
        Spec::value("subnet", None, "strings"),
    ];

    fn flag_value(specs: &'static [Spec], args: &[&str], flag: &str) -> String {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let parsed = super::super::flags::parse(specs, &args, false).expect("the flags parse");
        let invoked = Invoked::Command { path: "run".to_owned(), specs, help: "", parsed: Some(parsed), set: Vec::new() };
        match hook_function(&invoked, "flagValue", &[Value::Str(flag.to_owned())]) {
            Ok(Value::Str(value)) => value,
            other => panic!("{flag}: {other:?}"),
        }
    }

    /// pflag's `Value.String` as Docker CLI 29.10.0 reads it in a hook
    /// template: a repeated flag renders the aggregate its type holds, and
    /// `run` and `create`'s flags render as Docker's option types render
    /// (`opts.ListOpts`, `opts.MemBytes`, `opts.NanoCPUs`, `opts.MountOpt`,
    /// `opts.UlimitOpt`, `opts.GpuOpts`), which the pinned CLI's answers to
    /// the same templates pinned. A `run --env` order is Go's map order in
    /// Docker, which varies between runs.
    #[test]
    fn flag_values_render_as_dockers_types_do() {
        let run = |args: &[&str], flag: &str| flag_value(super::super::commands::copts::COMMON, args, flag);
        let label = ["--label", "a=b", "--label", "c=d", "alpine"];
        assert_eq!(run(&label, "label"), "[a=b c=d]", "opts.ListOpts");
        assert_eq!(run(&["--memory", "1m", "alpine"], "memory"), "1MiB", "opts.MemBytes");
        assert_eq!(run(&["--memory", "1536", "alpine"], "memory"), "1.5KiB");
        assert_eq!(run(&["--memory", "1536k", "alpine"], "memory"), "1.5MiB");
        assert_eq!(run(&["--memory-swap", "-1", "alpine"], "memory-swap"), "-1B", "opts.MemSwapBytes");
        assert_eq!(run(&["--cpus", "1.5", "alpine"], "cpus"), "1.500", "opts.NanoCPUs");
        assert_eq!(run(&["--cpus", "2", "alpine"], "cpus"), "2.000");
        assert_eq!(run(&["--cpus", "0.25", "alpine"], "cpus"), "0.250");
        assert_eq!(run(&["--health-interval", "90s", "alpine"], "health-interval"), "1m30s", "pflag's duration");
        assert_eq!(run(&["--health-timeout", "1h2m", "alpine"], "health-timeout"), "1h2m0s");
        assert_eq!(run(&["--cpu-shares", "010", "alpine"], "cpu-shares"), "8", "pflag parses base 0 and prints decimal");
        assert_eq!(run(&["--blkio-weight", "300", "alpine"], "blkio-weight"), "300");
        assert_eq!(run(&["--ip", "10.0.0.2", "alpine"], "ip"), "10.0.0.2", "opts.IPOpt");
        assert_eq!(run(&["--sysctl", "net.ipv4.ip_forward=1", "--sysctl", "net.ipv4.conf.all.forwarding=1", "alpine"], "sysctl"), "map[net.ipv4.conf.all.forwarding:1 net.ipv4.ip_forward:1]", "opts.MapOpts, keys sorted");
        assert_eq!(run(&["--ulimit", "nofile=1024:2048", "--ulimit", "nproc=1:2", "alpine"], "ulimit"), "[nofile=1024:2048 nproc=1:2]", "opts.UlimitOpt");
        assert_eq!(run(&["--umask", "0022", "alpine"], "umask"), "0022", "opts.UmaskOpt");
        assert_eq!(run(&["--umask", "0", "alpine"], "umask"), "0000");
        assert_eq!(run(&["--mount", "type=bind,src=/tmp,dst=/x", "--mount", "type=volume,src=v,dst=/y", "alpine"], "mount"), "bind /tmp /x, volume v /y", "opts.MountOpt");
        assert_eq!(run(&["--network", "host", "alpine"], "network"), "", "opts.NetworkOpt renders nothing");
        assert_eq!(run(&["--gpus", "all", "alpine"], "gpus"), "{ -1 [] [[gpu]] map[]}", "opts.GpuOpts");
        assert_eq!(run(&["--gpus", "2", "alpine"], "gpus"), "{ 2 [] [[gpu]] map[]}");
        assert_eq!(run(&["--gpus", "device=0,1", "alpine"], "gpus"), "{ 1 [0] [[gpu]] map[]}", "the second CSV field is the count");
        assert_eq!(run(&["--gpus", "all", "--gpus", "device=0", "alpine"], "gpus"), "{ -1 [] [[gpu]] map[]}, { 0 [0] [[gpu]] map[]}");
        assert_eq!(run(&["--annotation", "a=b", "--annotation", "c=d", "alpine"], "annotation"), "map[a:b c:d]");
        assert_eq!(run(&["-p", "80:80", "-p", "443:443", "alpine"], "publish"), "[80:80 443:443]");
        assert_eq!(run(&["-e", "X=1", "-e", "Y=2", "alpine"], "env"), "[X=1 Y=2]");
        assert_eq!(run(&["-l", "a=b", "-l", "c=d", "--label", "x", "alpine"], "label"), "[a=b c=d x]");
        assert_eq!(run(&["--add-host", "h:1.2.3.4", "--add-host", "g:1.2.3.5", "alpine"], "add-host"), "[h:1.2.3.4 g:1.2.3.5]");
        assert_eq!(run(&["--dns", "1.1.1.1", "--dns", "8.8.8.8", "alpine"], "dns"), "[1.1.1.1 8.8.8.8]");
        assert_eq!(run(&["--tmpfs", "/a", "--tmpfs", "/b", "alpine"], "tmpfs"), "[/a /b]");
        assert_eq!(run(&["--name", "n", "alpine"], "name"), "n", "pflag's string");
        assert_eq!(run(&["--restart", "always", "alpine"], "restart"), "always");
        assert_eq!(run(&["--hostname", "h", "alpine"], "hostname"), "h");
        assert_eq!(run(&["--init", "alpine"], "init"), "true", "pflag's bool");
        assert_eq!(flag_value(OTHERS, &["--filter", "label=a,b", "--filter", "label=c", "ps"], "filter"), r#"{"label":{"a,b":true,"c":true}}"#, "opts.FilterOpt");
        assert_eq!(flag_value(OTHERS, &["--platform", "linux/amd64", "--platform", "linux/arm64", "x"], "platform"), "[linux/amd64,linux/arm64]", "pflag's string slice");
        assert_eq!(flag_value(OTHERS, &["--docker", "host=tcp://1.2.3.4:2375", "--docker", "ca=/x", "c9"], "docker"), "[ca=/x,host=tcp://1.2.3.4:2375]", "pflag's string-to-string, keys sorted");
        assert_eq!(flag_value(OTHERS, &["--gateway", "10.1.0.1,10.2.0.1", "net1"], "gateway"), "[10.1.0.1,10.2.0.1]", "pflag's IP slice");
        assert_eq!(flag_value(OTHERS, &["--ip-range", "10.1.5.7/24", "net1"], "ip-range"), "[10.1.5.0/24]", "pflag's IP-net slice, host bits cleared");
        assert_eq!(flag_value(OTHERS, &["--subnet", "10.1.0.0/16,10.2.0.0/16", "net1"], "subnet"), "[10.1.0.0/16,10.2.0.0/16]");
    }
}
