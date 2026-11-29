//! `context create`, `export`, `import`, `inspect`, `ls`, `rm`, `show`,
//! `update` and `use`: Docker's `cli/command/context`, over the context
//! store in the selected config directory (`context_store.rs`).
//!
//! The context these commands call current is Docker's
//! (`resolveContextName`): `--context`, then `-H` or `DOCKER_HOST` (the
//! default context), then `DOCKER_CONTEXT`, then `currentContext` in
//! `config.json`, else the default context, whose endpoint is the ctrs
//! socket. Endpoint selection does not read `currentContext`
//! (`endpoint::resolve`), so `context use` writes it for the Docker CLI and
//! other clients and says that `ctrs client` does not follow it.
//!
//! `ctrs client` reaches engines only over Unix sockets, so it never
//! writes a context whose Docker endpoint is anything else: `create`,
//! `update` and `import` refuse one and write nothing. Contexts other
//! clients made are listed, inspected, exported and removed whatever
//! their endpoint.

use super::auth::ConfigDoc;
use super::context_store;
use super::context_store::DockerContext;
use super::context_store::DockerEndpoint;
use super::context_store::Endpoint;
use super::context_store::Metadata;
use super::context_store::Store;
use super::context_store::TlsEndpoint;
use super::context_store::TlsFiles;
use super::context_store::DOCKER_ENDPOINT;
use super::endpoint;
use super::flags::Spec;
use super::format;
use super::inspect;
use super::opts;
use super::streams;
use super::template::Options;
use super::value::indent;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const CREATE_FLAGS: &[Spec] = &[Spec::value("description", None, "string"), Spec::checked("docker", None, "stringToString", check_docker), Spec::value("from", None, "string")];
const UPDATE_FLAGS: &[Spec] = &[Spec::value("description", None, "string"), Spec::checked("docker", None, "stringToString", check_docker)];

const CREATE: CommandSpec = CommandSpec { path: "context create", usage: "context create [OPTIONS] CONTEXT", help: CONTEXT_CREATE_HELP, flags: CREATE_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const EXPORT: CommandSpec = CommandSpec { path: "context export", usage: "context export [OPTIONS] CONTEXT [FILE|-]", help: CONTEXT_EXPORT_HELP, flags: &[], arity: Arity::Between(1, 2), interspersed: true, older_help: None };
const IMPORT: CommandSpec = CommandSpec { path: "context import", usage: "context import CONTEXT FILE|-", help: CONTEXT_IMPORT_HELP, flags: &[], arity: Arity::Exactly(2), interspersed: true, older_help: None };
const LS: CommandSpec = CommandSpec { path: "context ls", usage: "context ls [OPTIONS]", help: CONTEXT_LS_HELP, flags: &[Spec::value("format", None, "string"), Spec::bool("quiet", Some('q'))], arity: Arity::None, interspersed: true, older_help: None };
const INSPECT: CommandSpec = CommandSpec { path: "context inspect", usage: "context inspect [OPTIONS] [CONTEXT] [CONTEXT...]", help: CONTEXT_INSPECT_HELP, flags: &[Spec::value("format", Some('f'), "string")], arity: Arity::AtLeast(0), interspersed: true, older_help: None };
const RM: CommandSpec = CommandSpec { path: "context rm", usage: "context rm CONTEXT [CONTEXT...]", help: CONTEXT_RM_HELP, flags: &[Spec::bool("force", Some('f'))], arity: Arity::AtLeast(1), interspersed: true, older_help: None };
const SHOW: CommandSpec = CommandSpec { path: "context show", usage: "context show", help: CONTEXT_SHOW_HELP, flags: &[], arity: Arity::None, interspersed: true, older_help: None };
const UPDATE: CommandSpec = CommandSpec { path: "context update", usage: "context update [OPTIONS] CONTEXT", help: CONTEXT_UPDATE_HELP, flags: UPDATE_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const USE: CommandSpec = CommandSpec { path: "context use", usage: "context use CONTEXT", help: CONTEXT_USE_HELP, flags: &[], arity: Arity::CobraExactly(1), interspersed: true, older_help: None };

/// The current context as the Docker CLI resolves it
/// (`resolveContextName`), `currentContext` included.
pub fn current(cli: &Cli) -> String {
    if let Some(name) = &cli.globals.context {
        return name.clone();
    }
    if cli.globals.host.is_some() || cli.env.get("DOCKER_HOST").is_some() {
        return endpoint::DEFAULT_CONTEXT.to_owned();
    }
    if let Some(name) = cli.env.get("DOCKER_CONTEXT") {
        return name.to_owned();
    }
    cli.config.current_context.clone().unwrap_or_else(|| endpoint::DEFAULT_CONTEXT.to_owned())
}

/// The default context's endpoint: `-H`, else `DOCKER_HOST`, else the ctrs
/// socket.
fn default_host(cli: &Cli) -> String {
    match cli.globals.host.as_deref().or_else(|| cli.env.get("DOCKER_HOST")) {
        Some(host) => endpoint::parse_host(host).unwrap_or_else(|_| host.to_owned()),
        None => crate::client::socket().map_or_else(|_| format!("unix://{}", endpoint::DOCKER_DEFAULT_SOCKET), |s| format!("unix://{}", s.display())),
    }
}

/// The default context, as Docker's store resolves it.
fn default_metadata(cli: &Cli) -> Metadata {
    Metadata {
        name: endpoint::DEFAULT_CONTEXT.to_owned(),
        context: Some(DockerContext::default()),
        endpoints: vec![(DOCKER_ENDPOINT.to_owned(), Endpoint::Docker(Some(DockerEndpoint { host: default_host(cli), skip_tls_verify: false })))],
    }
}

/// `GetMetadata` through the store that knows the default context.
fn metadata(cli: &Cli, name: &str) -> Result<Metadata, context_store::Error> {
    if name == endpoint::DEFAULT_CONTEXT {
        return Ok(default_metadata(cli));
    }
    Store::new(&cli.config_dir).get(name)
}

/// A context's TLS files; the default context has none.
fn tls_data(cli: &Cli, name: &str) -> Result<Vec<TlsEndpoint>, String> {
    if name == endpoint::DEFAULT_CONTEXT {
        return Ok(Vec::new());
    }
    Store::new(&cli.config_dir).tls_data(name)
}

/// The refusal for a Docker endpoint `ctrs client` cannot use.
fn refuse_endpoint(cli: &Cli, host: &str) -> Result<(), Failure> {
    if host.is_empty() || host.starts_with("unix://") {
        return Ok(());
    }
    let scheme = host.split_once("://").map_or("tcp", |(scheme, _)| scheme);
    Err(Failure::general(format!("{}: {scheme}:// endpoints are not supported, only unix:// sockets ({host}); the context is not written", cli.program)))
}

/// pflag's `stringToString` value: one `key=value`, or a CSV record of
/// them.
fn string_to_string(value: &str) -> Result<Vec<(String, String)>, String> {
    let pairs = match value.matches('=').count() {
        0 => return Err(format!("{value} must be formatted as key=value")),
        1 => vec![value.trim_matches('"').to_owned()],
        _ => opts::csv_record(value)?,
    };
    pairs.iter().map(|pair| pair.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())).ok_or_else(|| format!("{pair} must be formatted as key=value"))).collect()
}

fn check_docker(value: &str) -> Result<(), String> {
    string_to_string(value).map(|_| ())
}

/// Every `--docker` value merged, later keys replacing earlier ones; `None`
/// when the flag was not given.
fn docker_config(parsed: &super::flags::Parsed) -> Option<Vec<(String, String)>> {
    let values = parsed.all("docker");
    if values.is_empty() {
        return None;
    }
    let mut config: Vec<(String, String)> = Vec::new();
    for value in values {
        for (k, v) in string_to_string(value).unwrap_or_default() {
            match config.iter_mut().find(|(key, _)| *key == k) {
                Some(slot) => slot.1 = v,
                None => config.push((k, v)),
            }
        }
    }
    Some(config)
}

/// `getDockerEndpointMetadataAndTLS`: the endpoint `--docker` describes and
/// its TLS files.
fn docker_endpoint(cli: &Cli, config: &[(String, String)]) -> Result<(DockerEndpoint, Option<TlsFiles>), String> {
    let mut unknown: Vec<&str> = config.iter().map(|(k, _)| k.as_str()).filter(|k| !matches!(*k, "from" | "host" | "ca" | "cert" | "key" | "skip-tls-verify")).collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(unknown.iter().map(|k| format!("unrecognized config key: {k}")).collect::<Vec<_>>().join("\n"));
    }
    let get = |key: &str| config.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    if let Some(from) = get("from") {
        let meta = metadata(cli, from).map_err(|e| e.message)?;
        return match meta.endpoints.into_iter().find(|(name, _)| name == DOCKER_ENDPOINT) {
            Some((_, Endpoint::Docker(Some(docker)))) => Ok((docker, None)),
            _ => Err(format!("unable to get endpoint from context {}", opts::go_quote(from))),
        };
    }
    let mut files = Vec::new();
    for (key, file) in [("ca", "ca.pem"), ("cert", "cert.pem"), ("key", "key.pem")] {
        if let Some(path) = get(key).filter(|p| !p.is_empty()) {
            let data = std::fs::read(path).map_err(|e| format!("open {path}: {}", super::errno_text(&e)))?;
            files.push((file.to_owned(), data));
        }
    }
    let skip_tls_verify = match get("skip-tls-verify") {
        None => false,
        Some(v) => parse_bool(v).ok_or_else(|| format!("skip-tls-verify: parsing {}: invalid syntax", opts::go_quote(v)))?,
    };
    let host = get("host").unwrap_or("").to_owned();
    if !host.is_empty() && host.split_once("://").is_none_or(|(_, addr)| addr.is_empty()) {
        return Err(format!("unable to apply docker endpoint options: unable to parse docker host `{host}`"));
    }
    Ok((DockerEndpoint { host, skip_tls_verify }, (!files.is_empty()).then_some(files)))
}

/// `strconv.ParseBool`.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// `checkContextNameForCreation`.
fn check_new_name(cli: &Cli, name: &str) -> Result<(), Failure> {
    context_store::validate_name(name).map_err(Failure::general)?;
    match Store::new(&cli.config_dir).get(name) {
        Err(e) if e.not_found => Ok(()),
        Err(e) => Err(Failure::general(format!("error while getting existing contexts: {}", e.message))),
        Ok(_) => Err(Failure::general(format!("context {} already exists", opts::go_quote(name)))),
    }
}

/// `store.Import` after the archive was read: the metadata under the new
/// name, then its TLS files.
fn import_into(cli: &Cli, name: &str, imported: &context_store::Imported) -> Result<(), Failure> {
    if let Some(host) = context_store::imported_host(&imported.meta) {
        refuse_endpoint(cli, &host)?;
    }
    let store = Store::new(&cli.config_dir);
    store.write(name, &context_store::imported_json(&imported.meta, name)).map_err(Failure::general)?;
    store.reset_tls(name, &imported.tls).map_err(Failure::general)
}

pub fn create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &CREATE, args)? else { return Ok(()) };
    let name = parsed.args[0].clone();
    check_new_name(cli, &name)?;
    let description = parsed.last("description").unwrap_or("").to_owned();
    let docker = docker_config(&parsed);
    let from = parsed.last("from").unwrap_or("").to_owned();
    if from.is_empty() && docker.is_none() || !from.is_empty() {
        if docker.as_ref().is_some_and(|d| !d.is_empty()) {
            return Err(Failure::general("cannot use --docker flag when --from is set"));
        }
        let source = if from.is_empty() { current(cli) } else { from };
        let mut meta = metadata(cli, &source).map_err(|e| Failure::general(e.message))?;
        let described = if description.is_empty() { meta.description() } else { description };
        let mut context = meta.context.take().unwrap_or_default();
        context.description = described;
        meta.context = Some(context);
        let tls = tls_data(cli, &source).map_err(Failure::general)?;
        let archive = context_store::export_archive(&meta.to_json(), &tls);
        let imported = context_store::read_import(archive.as_slice()).map_err(Failure::general)?;
        import_into(cli, &name, &imported)?;
    } else {
        let config = docker.unwrap_or_default();
        let (docker, files) = docker_endpoint(cli, &config).map_err(|e| Failure::general(format!("unable to create docker endpoint config: {e}")))?;
        refuse_endpoint(cli, &docker.host)?;
        let meta = Metadata { name: name.clone(), context: Some(DockerContext { description, additional: Vec::new() }), endpoints: vec![(DOCKER_ENDPOINT.to_owned(), Endpoint::Docker(Some(docker)))] };
        let store = Store::new(&cli.config_dir);
        store.write(&name, &meta.to_json()).map_err(Failure::general)?;
        let tls: Vec<TlsEndpoint> = files.map(|f| vec![(DOCKER_ENDPOINT.to_owned(), f)]).unwrap_or_default();
        store.reset_tls(&name, &tls).map_err(Failure::general)?;
    }
    cli.out(&format!("{name}\n"))?;
    cli.err(&format!("Successfully created context {}\n", opts::go_quote(&name)))
}

pub fn export(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &EXPORT, args)? else { return Ok(()) };
    let name = parsed.args[0].clone();
    if name != endpoint::DEFAULT_CONTEXT {
        context_store::validate_name(&name).map_err(Failure::general)?;
    }
    let dest = parsed.args.get(1).cloned().unwrap_or_else(|| format!("{name}.dockercontext"));
    let archive = |cli: &Cli| -> Result<Vec<u8>, Failure> {
        let meta = metadata(cli, &name).map_err(|e| Failure::general(e.message))?;
        let tls = tls_data(cli, &name).map_err(Failure::general)?;
        Ok(context_store::export_archive(&meta.to_json(), &tls))
    };
    if dest == "-" {
        if streams::STDOUT.is_terminal() {
            return Err(Failure::general("cowardly refusing to export to a terminal, specify a file path"));
        }
        let bytes = archive(cli)?;
        return cli.out_bytes(&bytes);
    }
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&dest)
    };
    let mut file = file.map_err(|e| Failure::general(format!("open {dest}: {}", super::errno_text(&e))))?;
    let written = archive(cli).and_then(|bytes| std::io::Write::write_all(&mut file, &bytes).map_err(|e| Failure::general(super::errno_text(&e))));
    if let Err(e) = written {
        drop(file);
        let _ = std::fs::remove_file(&dest);
        return Err(e);
    }
    cli.err(&format!("Written file {}\n", opts::go_quote(&dest)))
}

pub fn import(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &IMPORT, args)? else { return Ok(()) };
    let (name, source) = (parsed.args[0].clone(), parsed.args[1].clone());
    check_new_name(cli, &name)?;
    let imported = if source == "-" {
        context_store::read_import(std::io::stdin().lock())
    } else {
        let file = std::fs::File::open(&source).map_err(|e| Failure::general(format!("open {source}: {}", super::errno_text(&e))))?;
        context_store::read_import(std::io::BufReader::new(file))
    };
    let imported = imported.map_err(Failure::general)?;
    import_into(cli, &name, &imported)?;
    cli.out(&format!("{name}\n"))?;
    cli.err(&format!("Successfully imported context {}\n", opts::go_quote(&name)))
}

pub fn rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &RM, args)? else { return Ok(()) };
    let force = parsed.bool("force");
    let current = current(cli);
    let store = Store::new(&cli.config_dir);
    let mut errors = Vec::new();
    for name in &parsed.args {
        if name == endpoint::DEFAULT_CONTEXT {
            errors.push("context \"default\" cannot be removed".to_owned());
            continue;
        }
        if *name == current {
            if !force {
                errors.push(format!("context {} is in use, set -f flag to force remove", opts::go_quote(name)));
                continue;
            }
            let mut doc = ConfigDoc::load_for(cli);
            if doc.current_context() == *name {
                doc.set_current_context("");
                if let Err(e) = doc.save() {
                    errors.push(e);
                    continue;
                }
            }
        }
        if !force && !store.meta_dir(name).exists() {
            errors.push(format!("context {} does not exist", opts::go_quote(name)));
            continue;
        }
        match store.remove(name) {
            Ok(()) => cli.out(&format!("{name}\n"))?,
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

pub fn update(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &UPDATE, args)? else { return Ok(()) };
    let name = parsed.args[0].clone();
    context_store::validate_name(&name).map_err(Failure::general)?;
    let store = Store::new(&cli.config_dir);
    let mut meta = store.get(&name).map_err(|e| Failure::general(e.message))?;
    let mut context = meta.context.take().unwrap_or_default();
    if let Some(description) = parsed.last("description").filter(|d| !d.is_empty()) {
        context.description = description.to_owned();
    }
    meta.context = Some(context);
    let mut files = None;
    if let Some(config) = docker_config(&parsed) {
        let (docker, tls) = docker_endpoint(cli, &config).map_err(|e| Failure::general(format!("unable to create docker endpoint config: {e}")))?;
        meta.set_docker(docker);
        files = Some(tls.unwrap_or_default());
    }
    if let Ok(docker) = meta.docker() {
        refuse_endpoint(cli, &docker.host)?;
    }
    store.write(&name, &meta.to_json()).map_err(Failure::general)?;
    if let Some(files) = files {
        store.reset_endpoint_tls(&name, DOCKER_ENDPOINT, &files).map_err(Failure::general)?;
    }
    cli.out(&format!("{name}\n"))?;
    cli.err(&format!("Successfully updated context {}\n", opts::go_quote(&name)))
}

pub fn ls(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &LS, args)? else { return Ok(()) };
    let current = current(cli);
    let mut rows: Vec<(String, bool, String, String, String)> = Vec::new();
    let mut stored = Store::new(&cli.config_dir).list().map_err(Failure::general)?;
    stored.push(default_metadata(cli));
    let mut found = false;
    for s in &stored {
        let is_current = s.name == current;
        found |= is_current;
        let (host, error) = match s.docker() {
            Ok(docker) => (docker.host, String::new()),
            Err(e) => (String::new(), e),
        };
        rows.push((s.name.clone(), is_current, s.description(), host, error));
    }
    if !found {
        let error = metadata(cli, &current).err().map(|e| e.message).unwrap_or_default();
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
            embedded: Vec::new(),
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
        embedded: Vec::new(),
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
    let store = Store::new(&cli.config_dir);
    let stored = store.get(name).map_err(|e| e.message)?;
    let mut out = stored.to_json();
    out.pop();
    if out.len() > 1 {
        out.push(',');
    }
    out.push_str("\"TLSMaterial\":{");
    for (i, (endpoint, files)) in store.tls_files(name)?.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        super::value::json_string(&mut out, endpoint, true);
        out.push(':');
        if files.is_empty() {
            out.push_str("null");
        } else {
            out.push_str(&format!("[{}]", files.iter().map(|f| escaped(f)).collect::<Vec<_>>().join(",")));
        }
    }
    out.push_str(&format!("}},\"Storage\":{{\"MetadataPath\":{},\"TLSPath\":{}}}}}", escaped(&store.meta_dir(name).display().to_string()), escaped(&store.tls_dir(name).display().to_string())));
    Ok(out)
}

pub fn use_context(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &USE, args)? else { return Ok(()) };
    let name = parsed.args[0].clone();
    let mut value = String::new();
    if name != endpoint::DEFAULT_CONTEXT {
        context_store::validate_name(&name).map_err(Failure::general)?;
        Store::new(&cli.config_dir).get(&name).map_err(|e| Failure::general(e.message))?;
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

const CONTEXT_CREATE_HELP: &str = "Create a context

Docker endpoint config:

NAME                DESCRIPTION
from                Copy named context's Docker endpoint configuration
host                Docker endpoint on which to connect
ca                  Trust certs signed only by this CA
cert                Path to TLS certificate file
key                 Path to TLS key file
skip-tls-verify     Skip TLS certificate validation

Example:

$ {program} context create my-context --description \"some description\" --docker \"host=tcp://myserver:2376,ca=~/ca-file,cert=~/cert-file,key=~/key-file\"

Options:
      --description string      Description of the context
      --docker stringToString   set the docker endpoint (default [])
      --from string             create context from a named context
";

const CONTEXT_EXPORT_HELP: &str = "Export a context to a tar archive FILE or a tar stream on STDOUT.
";

const CONTEXT_IMPORT_HELP: &str = "Import a context from a tar or zip file
";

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

const CONTEXT_RM_HELP: &str = "Remove one or more contexts

Aliases:
  {program} context rm, {program} context remove

Options:
  -f, --force   Force the removal of a context in use
";

const CONTEXT_SHOW_HELP: &str = "Print the name of the current context
";

const CONTEXT_UPDATE_HELP: &str = "Update a context

Docker endpoint config:

NAME                DESCRIPTION
from                Copy named context's Docker endpoint configuration
host                Docker endpoint on which to connect
ca                  Trust certs signed only by this CA
cert                Path to TLS certificate file
key                 Path to TLS key file
skip-tls-verify     Skip TLS certificate validation

Example:

$ {program} context update my-context --description \"some description\" --docker \"host=tcp://myserver:2376,ca=~/ca-file,cert=~/cert-file,key=~/key-file\"

Options:
      --description string      Description of the context
      --docker stringToString   set the docker endpoint (default [])
";

const CONTEXT_USE_HELP: &str = "Set the default docker context
";
