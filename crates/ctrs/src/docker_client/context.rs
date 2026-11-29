//! `context ls`, `inspect`, `show` and `use`: Docker's
//! `cli/command/context`, over the context store in the selected config
//! directory.
//!
//! The current context follows `ctrs client`'s endpoint precedence
//! (`docs/decisions.md`, 2026-11-28): `--context`, then `-H` or
//! `DOCKER_HOST` (the default context), then `DOCKER_CONTEXT`, else the
//! default context, whose endpoint is the ctrs socket. `currentContext` in
//! `config.json` is not read. `context use` still writes it, as Docker
//! does, for the Docker CLI and other clients that read it, and says that
//! `ctrs client` does not follow it.

use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;

use super::auth::ConfigDoc;
use super::endpoint;
use super::flags::Spec;
use super::format;
use super::inspect;
use super::opts;
use super::template::Options;
use super::value::indent;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const LS: CommandSpec = CommandSpec { path: "context ls", usage: "context ls [OPTIONS]", help: CONTEXT_LS_HELP, flags: &[Spec::value("format", None, "string"), Spec::bool("quiet", Some('q'))], arity: Arity::None, interspersed: true, older_help: None };
const INSPECT: CommandSpec = CommandSpec { path: "context inspect", usage: "context inspect [OPTIONS] [CONTEXT] [CONTEXT...]", help: CONTEXT_INSPECT_HELP, flags: &[Spec::value("format", Some('f'), "string")], arity: Arity::AtLeast(0), interspersed: true, older_help: None };
const SHOW: CommandSpec = CommandSpec { path: "context show", usage: "context show", help: CONTEXT_SHOW_HELP, flags: &[], arity: Arity::None, interspersed: true, older_help: None };
const USE: CommandSpec = CommandSpec { path: "context use", usage: "context use CONTEXT", help: CONTEXT_USE_HELP, flags: &[], arity: Arity::CobraExactly(1), interspersed: true, older_help: None };

const DEFAULT_DESCRIPTION: &str = "Current DOCKER_HOST based configuration";

/// One stored context's metadata.
struct Stored {
    name: String,
    description: String,
    host: Result<String, String>,
    raw: Value,
    meta_dir: PathBuf,
}

fn context_dir(name: &str) -> String {
    let digest = sha2::Sha256::digest(name.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The context `ctrs client` uses now.
pub fn current(cli: &Cli) -> String {
    if let Some(name) = &cli.globals.context {
        return name.clone();
    }
    if cli.globals.host.is_some() || cli.env.get("DOCKER_HOST").is_some() {
        return endpoint::DEFAULT_CONTEXT.to_owned();
    }
    cli.env.get("DOCKER_CONTEXT").map_or_else(|| endpoint::DEFAULT_CONTEXT.to_owned(), str::to_owned)
}

/// The default context's endpoint: `DOCKER_HOST`, else the ctrs socket.
fn default_host(cli: &Cli) -> String {
    match cli.env.get("DOCKER_HOST") {
        Some(host) => endpoint::parse_host(host).unwrap_or_else(|_| host.to_owned()),
        None => crate::client::socket().map_or_else(|_| format!("unix://{}", endpoint::DOCKER_DEFAULT_SOCKET), |s| format!("unix://{}", s.display())),
    }
}

fn read_stored(meta_dir: &Path) -> Result<Stored, String> {
    let file = meta_dir.join("meta.json");
    let bytes = std::fs::read(&file).map_err(|e| format!("open {}: {}", file.display(), super::errno_text(&e)))?;
    let raw = parse_json(&bytes).map_err(|e| format!("parsing {}: {}", file.display(), e.0))?;
    let name = raw.get("Name").map(|v| v.text().to_owned()).unwrap_or_default();
    let description = raw.get("Metadata").and_then(|m| m.get("Description")).map(|v| v.text().to_owned()).unwrap_or_default();
    let host = match raw.get("Endpoints").and_then(|e| e.get("docker")) {
        None => Err("cannot find docker endpoint in context".to_owned()),
        Some(docker) => {
            let host = docker.get("Host").map(|h| h.text().to_owned()).unwrap_or_default();
            Ok(if host.is_empty() { format!("unix://{}", endpoint::DOCKER_DEFAULT_SOCKET) } else { host })
        }
    };
    Ok(Stored { name, description, host, raw, meta_dir: meta_dir.to_owned() })
}

/// Every stored context, by name in natural order.
fn list(cli: &Cli) -> Result<Vec<Stored>, String> {
    let root = cli.config_dir.join("contexts").join("meta");
    let mut dirs = Vec::new();
    collect_meta_dirs(&root, &mut dirs);
    let mut out = Vec::new();
    for dir in dirs {
        match read_stored(&dir) {
            Ok(stored) => out.push(stored),
            Err(e) if e.contains("no such file or directory") => continue,
            Err(e) => return Err(format!("failed to read metadata: {e}")),
        }
    }
    out.sort_by(|a, b| opts::natural_cmp(&a.name, &b.name));
    Ok(out)
}

fn collect_meta_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if path.join("meta.json").is_file() {
                out.push(path.clone());
            }
            collect_meta_dirs(&path, out);
        }
    }
}

fn get(cli: &Cli, name: &str) -> Result<Stored, String> {
    let dir = cli.config_dir.join("contexts").join("meta").join(context_dir(name));
    read_stored(&dir).map_err(|e| {
        if e.contains("no such file or directory") { format!("context \"{name}\": context not found: {e}") } else { format!("context \"{name}\": {e}") }
    })
}

pub fn ls(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &LS, args)? else { return Ok(()) };
    let current = current(cli);
    let mut rows: Vec<(String, bool, String, String, String)> = Vec::new();
    let stored = list(cli).map_err(Failure::general)?;
    let mut found = false;
    for s in &stored {
        let is_current = s.name == current;
        found |= is_current;
        let (host, error) = match &s.host {
            Ok(h) => (h.clone(), String::new()),
            Err(e) => (String::new(), e.clone()),
        };
        rows.push((s.name.clone(), is_current, s.description.clone(), host, error));
    }
    let default_current = current == endpoint::DEFAULT_CONTEXT;
    rows.push((endpoint::DEFAULT_CONTEXT.to_owned(), default_current, DEFAULT_DESCRIPTION.to_owned(), default_host(cli), String::new()));
    found |= default_current;
    if !found {
        let error = get(cli, &current).err().unwrap_or_default();
        rows.push((current.clone(), true, String::new(), String::new(), error));
    }
    rows.sort_by(|a, b| opts::natural_cmp(&a.0, &b.0));
    let fmt = if parsed.bool("quiet") {
        "{{.Name}}".to_owned()
    } else {
        match parsed.last("format").unwrap_or("") {
            "" | "table" => "table {{.Name}}{{if .Current}} *{{end}}\t{{.Description}}\t{{.DockerEndpoint}}\t{{.Error}}".to_owned(),
            f => f.to_owned(),
        }
    };
    let values: Vec<Value> = rows
        .into_iter()
        .map(|(name, current, description, host, error)| {
            let fields = vec![
                ("Current", Value::Bool(current)),
                ("Name", Value::Str(name)),
                ("Description", Value::Str(description)),
                ("DockerEndpoint", Value::Str(host)),
                ("Error", Value::Str(format::ellipsis(&error, 45))),
            ];
            format::context("*formatter.clientContextContext", fields, Vec::new())
        })
        .collect();
    let header = format::header(&[("Name", "NAME"), ("Description", "DESCRIPTION"), ("DockerEndpoint", "DOCKER ENDPOINT"), ("Error", "ERROR")]);
    format::write(cli, &fmt, &header, &values)?;
    if cli.env.get("DOCKER_HOST").is_some() {
        cli.err("Warning: DOCKER_HOST environment variable overrides the active context. To use a context, either set the global --context flag, or unset DOCKER_HOST environment variable.\n")?;
    }
    Ok(())
}

pub fn show(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    if super::parse_command(cli, &SHOW, args)?.is_none() {
        return Ok(());
    }
    let name = current(cli);
    cli.out(&format!("{name}\n"))
}

pub fn inspect(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &INSPECT, args)? else { return Ok(()) };
    let refs = if parsed.args.is_empty() { vec![current(cli)] } else { parsed.args.clone() };
    let fmt = parsed.last("format").unwrap_or("").to_owned();
    let inspector = inspect::inspector(&fmt)?;
    let mut raws = Vec::new();
    let mut out = String::new();
    let mut errors = Vec::new();
    for name in &refs {
        let doc = match inspected(cli, name) {
            Ok(doc) => doc,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        match &inspector {
            inspect::Inspector::Template(t) => {
                let value = typed(parse_json(doc.as_bytes()).map_err(|e| Failure::general(e.0))?);
                match t.execute(&value, Options { missing_key_error: true, ..Options::default() }) {
                    Ok(text) => {
                        out.push_str(&text);
                        out.push('\n');
                    }
                    Err(e) => errors.push(format!("template parsing error: {}", e.message)),
                }
            }
            inspect::Inspector::Indented | inspect::Inspector::Compact => raws.push(doc),
        }
    }
    let text = match inspector {
        inspect::Inspector::Template(_) if out.is_empty() => "\n".to_owned(),
        inspect::Inspector::Template(_) => out,
        inspect::Inspector::Indented | inspect::Inspector::Compact => {
            let joined = format!("[{}]", raws.join(","));
            let rendered = if matches!(inspector, inspect::Inspector::Indented) { indent(joined.as_bytes(), "    ") } else { super::value::compact(joined.as_bytes()) };
            format!("{}\n", String::from_utf8_lossy(&rendered))
        }
    };
    cli.out(&text)?;
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

/// What a `context inspect` template sees: Docker's
/// `contextWithTLSListing`, which embeds `store.Metadata`, so `.Metadata`
/// is that struct and `.Metadata.Metadata` the context's own metadata.
fn typed(doc: Value) -> Value {
    let field = |key: &str| doc.get(key).cloned().unwrap_or(Value::Nil);
    let object = |type_name: &str, fields: Vec<(&str, Value)>| {
        Value::Object(std::rc::Rc::new(super::value::Object {
            type_name: type_name.to_owned(),
            fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            methods: Vec::new(),
            missing: super::value::Missing::Error,
            marshal: super::value::Marshal::Fields,
            json: None,
            display: None,
        }))
    };
    let metadata = object("store.Metadata", vec![("Name", field("Name")), ("Metadata", field("Metadata")), ("Endpoints", field("Endpoints"))]);
    let storage = doc.get("Storage");
    let storage = object("store.StorageInfo", vec![("MetadataPath", storage.and_then(|s| s.get("MetadataPath")).cloned().unwrap_or(Value::str(""))), ("TLSPath", storage.and_then(|s| s.get("TLSPath")).cloned().unwrap_or(Value::str("")))]);
    let fields = vec![("Name", field("Name")), ("Metadata", metadata), ("Endpoints", field("Endpoints")), ("TLSMaterial", field("TLSMaterial")), ("Storage", storage)];
    Value::Object(std::rc::Rc::new(super::value::Object {
        type_name: "context.contextWithTLSListing".to_owned(),
        fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        methods: Vec::new(),
        missing: super::value::Missing::Error,
        marshal: super::value::Marshal::Fields,
        json: Some(doc),
        display: None,
    }))
}

/// The JSON `context inspect` prints for one context, HTML-escaped as
/// `json.Marshal` writes it.
fn inspected(cli: &Cli, name: &str) -> Result<String, String> {
    let escaped = |text: &str| {
        let mut out = String::new();
        super::value::json_string(&mut out, text, true);
        out
    };
    if name == endpoint::DEFAULT_CONTEXT {
        return Ok(format!(
            "{{\"Name\":\"default\",\"Metadata\":{{}},\"Endpoints\":{{\"docker\":{{\"Host\":{},\"SkipTLSVerify\":false}}}},\"TLSMaterial\":{{}},\"Storage\":{{\"MetadataPath\":{memory},\"TLSPath\":{memory}}}}}",
            escaped(&default_host(cli)),
            memory = escaped("<IN MEMORY>")
        ));
    }
    let stored = get(cli, name)?;
    let id = context_dir(name);
    let tls_dir = cli.config_dir.join("contexts").join("tls").join(&id);
    let metadata = stored.raw.get("Metadata").map_or_else(|| "null".to_owned(), Value::to_json);
    let endpoints = stored.raw.get("Endpoints").map_or_else(|| "null".to_owned(), Value::to_json);
    Ok(format!(
        "{{\"Name\":{},\"Metadata\":{metadata},\"Endpoints\":{endpoints},\"TLSMaterial\":{},\"Storage\":{{\"MetadataPath\":{},\"TLSPath\":{}}}}}",
        escaped(&stored.name),
        tls_listing(&tls_dir),
        escaped(&stored.meta_dir.display().to_string()),
        escaped(&tls_dir.display().to_string())
    ))
}

/// `ListTLSFiles`: each endpoint directory and its file names.
fn tls_listing(dir: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else { return "{}".to_owned() };
    let mut endpoints: Vec<(String, Vec<String>)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let mut files: Vec<String> = std::fs::read_dir(&path).map(|r| r.flatten().filter(|f| f.path().is_file()).map(|f| f.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        files.sort();
        endpoints.push((entry.file_name().to_string_lossy().into_owned(), files));
    }
    endpoints.sort();
    let mut out = String::from("{");
    for (i, (name, files)) in endpoints.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        super::value::json_string(&mut out, name, true);
        out.push_str(":[");
        for (j, f) in files.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            super::value::json_string(&mut out, f, true);
        }
        out.push(']');
    }
    out.push('}');
    out
}

pub fn use_context(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &USE, args)? else { return Ok(()) };
    let name = parsed.args[0].clone();
    let mut value = String::new();
    if name != endpoint::DEFAULT_CONTEXT {
        validate_name(&name).map_err(Failure::general)?;
        get(cli, &name).map_err(Failure::general)?;
        value = name.clone();
    }
    let mut doc = ConfigDoc::load_for(cli);
    if doc.current_context() != value {
        doc.set_current_context(&value);
        doc.save().map_err(Failure::general)?;
    }
    cli.out(&format!("{name}\n"))?;
    cli.err(&format!("Current context is now {}\n", opts::go_quote(&name)))?;
    if name != endpoint::DEFAULT_CONTEXT && cli.env.get("DOCKER_HOST").is_some() {
        cli.err(&format!("Warning: DOCKER_HOST environment variable overrides the active context. To use {}, either set the global --context flag, or unset DOCKER_HOST environment variable.\n", opts::go_quote(&name)))?;
    }
    cli.err(&format!("{}: this sets the Docker CLI's current context; {} itself selects an engine only with --context, -H, DOCKER_HOST or DOCKER_CONTEXT\n", cli.program, cli.program))
}

/// `store.ValidateContextName`.
fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("context name cannot be empty".to_owned());
    }
    if name == "default" {
        return Err("\"default\" is a reserved context name".to_owned());
    }
    let b = name.as_bytes();
    let valid = b.len() >= 2 && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'+' | b'-'));
    if !valid {
        return Err(format!("context name {} is invalid, names are validated against regexp \"^[a-zA-Z0-9][a-zA-Z0-9_.+-]+$\"", opts::go_quote(name)));
    }
    Ok(())
}

const CONTEXT_INSPECT_HELP: &str = "Display detailed information on one or more contexts

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
";

const CONTEXT_LS_HELP: &str = "List contexts

Aliases:
  {program} context ls, {program} context list

Options:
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
  -q, --quiet           Only show context names
";

const CONTEXT_SHOW_HELP: &str = "Print the name of the current context
";

const CONTEXT_USE_HELP: &str = "Set the default docker context
";
