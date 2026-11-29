//! `inspect`, `container inspect` and `image inspect`: Docker's
//! `cli/command/system/inspect.go` and `cli/command/inspect/inspector.go`.
//!
//! Docker executes a template against its Go types first and against the
//! raw JSON (`missingkey=error`) when that fails. This client does the
//! same, with the engine's JSON in Docker's Go types (`gotype`).

use super::api::ApiError;
use super::api::Query;
use super::flags::Spec;
use super::gotype;
use super::gotypes;
use super::template::Options;
use super::template::Template;
use super::value::compact;
use super::value::indent;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const ALL_TYPES: &[&str] = &["config", "container", "image", "network", "node", "plugin", "secret", "service", "task", "volume"];

const INSPECT: CommandSpec = CommandSpec {
    path: "inspect",
    usage: "inspect [OPTIONS] NAME|ID [NAME|ID...]",
    help: "Return low-level information on Docker objects

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
  -s, --size            Display total file sizes if the type is container
      --type string     Only inspect objects of the given type
",
    flags: &[Spec::value("format", Some('f'), "string"), Spec::bool("size", Some('s')), Spec::value("type", None, "string")],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: None,
};

const CONTAINER: CommandSpec = CommandSpec {
    path: "container inspect",
    usage: "container inspect [OPTIONS] CONTAINER [CONTAINER...]",
    help: "Display detailed information on one or more containers

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
  -s, --size            Display total file sizes
",
    flags: &[Spec::value("format", Some('f'), "string"), Spec::bool("size", Some('s'))],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: None,
};

const IMAGE: CommandSpec = CommandSpec {
    path: "image inspect",
    usage: "image inspect [OPTIONS] IMAGE [IMAGE...]",
    help: "Display detailed information on one or more images

Options:
  -f, --format string     Format output using a custom template:
                          'json':             Print in JSON format
                          'TEMPLATE':         Print output using the
                          given Go template.
                          Refer to https://docs.docker.com/go/formatting/
                          for more information about formatting output
                          with templates
      --platform string   Inspect a specific platform of the
                          multi-platform image.
                          If the image or the server is not
                          multi-platform capable, the command will error
                          out if the platform does not match.
                          'os[/arch[/variant]]': Explicit platform (eg.
                          linux/amd64)
",
    flags: &[Spec::value("format", Some('f'), "string"), Spec::value("platform", None, "string")],
    arity: Arity::AtLeast(1),
    interspersed: true,
    older_help: Some(("1.49", IMAGE_HELP_BEFORE_1_49)),
};

const IMAGE_HELP_BEFORE_1_49: &str = "Display detailed information on one or more images

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
";

/// The Go type Docker decodes an object of `kind` into, for templates.
fn go_type(kind: &str, pointer: bool) -> Option<u16> {
    match kind {
        "container" if pointer => Some(gotypes::CONTAINER_INSPECT_PTR),
        "container" => Some(gotypes::CONTAINER_INSPECT),
        "image" => Some(gotypes::IMAGE_INSPECT),
        "network" => Some(gotypes::NETWORK_INSPECT),
        "volume" => Some(gotypes::VOLUME),
        _ => None,
    }
}

/// An object as a template sees it: the engine's JSON in Docker's Go type
/// for `kind` (`pointer` for the `*container.InspectResponse` that
/// `container inspect` gives its templates), or as JSON for a kind this
/// client has no type for.
pub fn typed(raw: &[u8], kind: &str, pointer: bool) -> Result<Value, Failure> {
    let value = parse_json(raw).map_err(|e| Failure::general(e.0))?;
    Ok(match go_type(kind, pointer) {
        Some(ty) => gotype::typed(Some(&value), ty),
        None => value,
    })
}

/// What to print for the objects found.
pub enum Inspector {
    Indented,
    Compact,
    Template(Template),
}

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &INSPECT, args)? else { return Ok(()) };
    let kind = parsed.last("type").unwrap_or("").to_owned();
    if parsed.is_set("type") && kind.is_empty() {
        return Err(Failure::general(format!("type is empty: must be one of \"{}\"", ALL_TYPES.join("\", \""))));
    }
    if !kind.is_empty() && !ALL_TYPES.contains(&kind.as_str()) {
        return Err(Failure::general(format!("unknown type: \"{kind}\": must be one of \"{}\"", ALL_TYPES.join("\", \""))));
    }
    let inspector = inspector(parsed.last("format").unwrap_or(""))?;
    let size = parsed.bool("size");
    inspect_all(cli, &parsed.args, &inspector, |cli, reference| find(cli, reference, &kind, size))
}

pub fn run_container(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &CONTAINER, args)? else { return Ok(()) };
    let inspector = inspector(parsed.last("format").unwrap_or(""))?;
    let size = parsed.bool("size");
    inspect_all(cli, &parsed.args, &inspector, |cli, reference| get(cli, "container", reference, size, true).map(Some))
}

/// `image inspect`; `--platform` needs API 1.49 (the flag's `version`
/// annotation) and goes to the engine as the OCI platform's JSON.
pub fn run_image(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &IMAGE, args)? else { return Ok(()) };
    super::opts::require_version(cli, parsed.is_set("platform"), "platform", "1.49")?;
    let platform = match parsed.last("platform").filter(|p| !p.is_empty()) {
        Some(p) => Some(super::opts::Platform::parse(p).map_err(Failure::general)?),
        None => None,
    };
    let inspector = inspector(parsed.last("format").unwrap_or(""))?;
    inspect_all(cli, &parsed.args, &inspector, |cli, reference| {
        let raw = fetch_image(cli, reference, platform.as_ref()).map_err(Failure::from)?;
        Ok(Some((typed(&raw, "image", false)?, raw)))
    })
}

fn fetch_image(cli: &mut Cli, reference: &str, platform: Option<&super::opts::Platform>) -> Result<Vec<u8>, ApiError> {
    let Some(platform) = platform else { return fetch(cli, "image", reference, false) };
    let id = reference.trim();
    if id.is_empty() {
        return Err(ApiError::Status { status: 400, message: "invalid image name or ID: value is empty".to_owned() });
    }
    let mut query = Query::new();
    query.push("platform", platform.json());
    let api = cli.api().map_err(|f| ApiError::Connect(f.message))?;
    api.get_body(&format!("/images/{id}/json"), &query, 256 << 20)
}

pub fn inspector(format: &str) -> Result<Inspector, Failure> {
    match format {
        "" => Ok(Inspector::Indented),
        "json" => Ok(Inspector::Compact),
        text => Template::parse("", text).map(Inspector::Template).map_err(|e| Failure::new(64, format!("template parsing error: {e}"))),
    }
}

pub type Found = Option<(Value, Vec<u8>)>;

/// `inspect.Inspect`: every reference is looked up and printed; the errors
/// are joined, one per line, and the status is 1.
pub fn inspect_all(cli: &mut Cli, references: &[String], inspector: &Inspector, mut lookup: impl FnMut(&mut Cli, &str) -> Result<Found, Failure>) -> Result<(), Failure> {
    cli.api()?;
    let mut raws: Vec<Vec<u8>> = Vec::new();
    let mut buffer = String::new();
    let mut errors: Vec<String> = Vec::new();
    for reference in references {
        let found = match lookup(cli, reference) {
            Ok(Some(found)) => found,
            Ok(None) => {
                errors.push(format!("error: no such object: {reference}"));
                continue;
            }
            Err(e) if e.exit == super::Exit::Code(1) => {
                errors.push(e.message);
                continue;
            }
            Err(e) => return Err(e),
        };
        match inspector {
            Inspector::Indented | Inspector::Compact => raws.push(found.1),
            Inspector::Template(t) => match execute(t, &found) {
                Ok(text) => {
                    buffer.push_str(&text);
                    buffer.push('\n');
                }
                Err(message) => errors.push(format!("template parsing error: {message}")),
            },
        }
    }
    let output = match inspector {
        Inspector::Indented | Inspector::Compact if raws.is_empty() => "[]\n".to_owned(),
        Inspector::Indented | Inspector::Compact => {
            let mut joined = b"[".to_vec();
            for (i, raw) in raws.iter().enumerate() {
                if i > 0 {
                    joined.push(b',');
                }
                joined.extend_from_slice(raw);
            }
            joined.push(b']');
            let rendered = if matches!(inspector, Inspector::Indented) { indent(&joined, "    ") } else { compact(&joined) };
            format!("{}\n", String::from_utf8_lossy(&rendered))
        }
        Inspector::Template(_) if buffer.is_empty() => "\n".to_owned(),
        Inspector::Template(_) => buffer,
    };
    cli.out(&output)?;
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

/// Docker's two passes: over its Go type, then, if that fails, over the
/// raw JSON with `missingkey=error`, whose error is the one reported.
fn execute(template: &Template, (typed, raw): &(Value, Vec<u8>)) -> Result<String, String> {
    let first = match template.execute(typed, Options::default()) {
        Ok(text) => return Ok(text),
        Err(e) => e.message,
    };
    let Ok(raw) = parse_json(raw) else { return Err(first) };
    template.execute(&raw, Options { missing_key_error: true, ..Options::default() }).map_err(|e| e.message)
}

/// One object of a type: its value in Docker's Go type and its raw JSON.
fn get(cli: &mut Cli, kind: &str, reference: &str, size: bool, pointer: bool) -> Result<(Value, Vec<u8>), Failure> {
    let raw = fetch(cli, kind, reference, size).map_err(Failure::from)?;
    Ok((typed(&raw, kind, pointer)?, raw))
}

fn fetch(cli: &mut Cli, kind: &str, reference: &str, size: bool) -> Result<Vec<u8>, ApiError> {
    let id = reference.trim();
    if id.is_empty() {
        return Err(ApiError::Status { status: 400, message: format!("invalid {kind} name or ID: value is empty") });
    }
    let name = id;
    let mut query = Query::new();
    let path = match kind {
        "container" => {
            if size {
                query.push("size", "1");
            }
            format!("/containers/{name}/json")
        }
        "image" => format!("/images/{name}/json"),
        "network" => format!("/networks/{name}"),
        "volume" => format!("/volumes/{name}"),
        "plugin" => format!("/plugins/{name}/json"),
        "service" => {
            query.push("insertDefaults", "true");
            format!("/services/{name}")
        }
        "task" => format!("/tasks/{name}"),
        "node" => format!("/nodes/{name}"),
        "secret" => format!("/secrets/{name}"),
        _ => format!("/configs/{name}"),
    };
    let api = cli.api().map_err(|f| ApiError::Connect(f.message))?;
    api.get_body(&path, &query, 256 << 20)
}

fn skippable(e: &ApiError) -> bool {
    e.is_not_found() || e.message().contains("not supported") || e.message().contains("invalid reference format")
}

/// `inspectAll`: each type in Docker's order; swarm types only on a swarm
/// manager; a type that does not have the object is skipped.
fn find(cli: &mut Cli, reference: &str, constraint: &str, size: bool) -> Result<Found, Failure> {
    const ORDER: &[(&str, bool, bool)] = &[
        ("container", true, false),
        ("image", false, false),
        ("network", false, false),
        ("volume", false, false),
        ("service", false, true),
        ("task", false, true),
        ("node", false, true),
        ("plugin", false, false),
        ("secret", false, true),
        ("config", false, true),
    ];
    let mut swarm: Option<bool> = None;
    for (kind, size_supported, swarm_object) in ORDER {
        if !constraint.is_empty() && *kind != constraint {
            continue;
        }
        if constraint.is_empty() && *swarm_object {
            let manager = match swarm {
                Some(m) => m,
                None => {
                    let m = swarm_manager(cli)?;
                    swarm = Some(m);
                    m
                }
            };
            if !manager {
                continue;
            }
        }
        match fetch(cli, kind, reference, size) {
            Ok(raw) => {
                if size && !size_supported {
                    cli.err(&format!("WARNING: --size ignored for {kind}\n"))?;
                }
                return Ok(Some((typed(&raw, kind, false)?, raw)));
            }
            Err(e) if constraint.is_empty() && skippable(&e) => continue,
            Err(e) => return Err(Failure::from(e)),
        }
    }
    Ok(None)
}

fn swarm_manager(cli: &mut Cli) -> Result<bool, Failure> {
    let api = cli.api()?;
    match api.get_body("/info", &Query::new(), 64 << 20) {
        Ok(body) => Ok(parse_json(&body).ok().and_then(|info| info.get("Swarm").and_then(|s| s.get("ControlAvailable")).map(Value::truthy)).unwrap_or(false)),
        Err(e) => {
            let line = format!("{}\n", e.message());
            cli.err(&line)?;
            Ok(false)
        }
    }
}
