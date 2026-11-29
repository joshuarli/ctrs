//! `tag`, `rmi` (`image rm`), `history` and `image prune`: Docker's
//! `cli/command/image`.

use super::api::ApiError;
use super::api::Query;
use super::flags::Spec;
use super::format;
use super::opts;
use super::opts::Platform;
use super::prune;
use super::ps;
use super::reference;
use super::reference::Named;
use super::transport::RequestBody;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const RM_FLAGS: &[Spec] = &[Spec::bool("force", Some('f')), Spec::bool("no-prune", None), Spec::value("platform", None, "strings")];
const HISTORY_FLAGS: &[Spec] = &[Spec::value("format", None, "string"), Spec::bool("human", Some('H')), Spec::bool("no-trunc", None), Spec::value("platform", None, "string"), Spec::bool("quiet", Some('q'))];
const PRUNE_FLAGS: &[Spec] = &[Spec::bool("all", Some('a')), Spec::value("filter", None, "filter"), Spec::bool("force", Some('f'))];

const TAG: CommandSpec = CommandSpec { path: "tag", usage: "tag SOURCE_IMAGE[:TAG] TARGET_IMAGE[:TAG]", help: TAG_HELP, flags: &[], arity: Arity::Exactly(2), interspersed: false, older_help: None };
const IMAGE_TAG: CommandSpec = CommandSpec { path: "image tag", usage: "image tag SOURCE_IMAGE[:TAG] TARGET_IMAGE[:TAG]", help: TAG_HELP, flags: &[], arity: Arity::Exactly(2), interspersed: false, older_help: None };
const RMI: CommandSpec = CommandSpec { path: "rmi", usage: "rmi [OPTIONS] IMAGE [IMAGE...]", help: RMI_HELP, flags: RM_FLAGS, arity: Arity::AtLeast(1), interspersed: true, older_help: Some(("1.50", RMI_HELP_OLD)) };
const IMAGE_RM: CommandSpec = CommandSpec { path: "image rm", usage: "image rm [OPTIONS] IMAGE [IMAGE...]", help: RMI_HELP, flags: RM_FLAGS, arity: Arity::AtLeast(1), interspersed: true, older_help: Some(("1.50", RMI_HELP_OLD)) };
const HISTORY: CommandSpec = CommandSpec { path: "history", usage: "history [OPTIONS] IMAGE", help: HISTORY_HELP, flags: HISTORY_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: Some(("1.48", HISTORY_HELP_OLD)) };
const IMAGE_HISTORY: CommandSpec = CommandSpec { path: "image history", usage: "image history [OPTIONS] IMAGE", help: HISTORY_HELP, flags: HISTORY_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: Some(("1.48", HISTORY_HELP_OLD)) };
const IMAGE_PRUNE: CommandSpec = CommandSpec { path: "image prune", usage: "image prune [OPTIONS]", help: IMAGE_PRUNE_HELP, flags: PRUNE_FLAGS, arity: Arity::None, interspersed: true, older_help: None };

const DANGLING_WARNING: &str = "WARNING! This will remove all dangling images.\nAre you sure you want to continue?";
const ALL_WARNING: &str = "WARNING! This will remove all images without at least one container associated to them.\nAre you sure you want to continue?";

pub fn tag(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_tag(cli, &TAG, args)
}

pub fn image_tag(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_tag(cli, &IMAGE_TAG, args)
}

fn run_tag(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let (source, target) = (&parsed.args[0], &parsed.args[1]);
    let invalid = |name: &str, e: String| Failure::general(format!("error parsing reference: {} is not a valid repository/tag: {e}", opts::go_quote(name)));
    reference::parse_any(source).map_err(|e| invalid(source, e))?;
    let named = Named::parse(target).map_err(|e| invalid(target, e))?;
    if named.digest.is_some() {
        return Err(Failure::general("refusing to create a tag with a digest reference"));
    }
    let named = named.tag_name_only();
    let mut query = Query::new();
    query.push("repo", named.name());
    if let Some(tag) = &named.tag {
        query.push("tag", tag.clone());
    }
    let api = cli.api()?;
    api.request("POST", &format!("/images/{source}/tag"), &query, RequestBody::Empty)?;
    Ok(())
}

pub fn rmi(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_rm(cli, &RMI, args)
}

pub fn image_rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_rm(cli, &IMAGE_RM, args)
}

fn run_rm(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let platforms = opts::string_slice(&parsed.all("platform")).map_err(|e| opts::invalid_flag(cli, spec, opts::flag(RM_FLAGS, "platform"), parsed.last("platform").unwrap_or(""), &e))?;
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.50")?;
    let force = parsed.bool("force");
    let mut query = Query::new();
    if force {
        query.push("force", "1");
    }
    if parsed.bool("no-prune") {
        query.push("noprune", "1");
    }
    let mut seen = Vec::new();
    for p in &platforms {
        let json = Platform::parse(p).map_err(Failure::general)?.json();
        if !seen.contains(&json) {
            seen.push(json);
        }
    }
    for json in seen {
        query.push("platforms", json);
    }
    let mut errors = Vec::new();
    let mut fatal = false;
    for image in &parsed.args {
        match remove(cli, image, &query) {
            Ok(items) => {
                let mut text = String::new();
                for item in items {
                    let deleted = item.get("Deleted").map(Value::text).unwrap_or("");
                    if deleted.is_empty() {
                        text.push_str(&format!("Untagged: {}\n", item.get("Untagged").map(Value::text).unwrap_or("")));
                    } else {
                        text.push_str(&format!("Deleted: {deleted}\n"));
                    }
                }
                cli.out(&text)?;
            }
            Err(e) => {
                fatal |= !e.is_not_found();
                errors.push(e.message().to_owned());
            }
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    let joined = errors.join("\n");
    if !force || fatal {
        return Err(Failure::general(joined));
    }
    cli.err(&format!("{joined}\n"))
}

fn remove(cli: &mut Cli, image: &str, query: &Query) -> Result<Vec<Value>, ApiError> {
    let api = cli.api().map_err(|f| ApiError::Connect(f.message))?;
    let mut response = api.request("DELETE", &format!("/images/{image}"), query, RequestBody::Empty)?;
    let body = response.body.read_to_end_limited(64 << 20).map_err(|e| ApiError::body(&e))?;
    Ok(parse_json(&body).map_err(|e| ApiError::Protocol(e.0))?.as_list().to_vec())
}

pub fn history(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_history(cli, &HISTORY, args)
}

pub fn image_history(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_history(cli, &IMAGE_HISTORY, args)
}

fn run_history(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.48")?;
    let human = !parsed.is_set("human") || parsed.bool("human");
    let mut query = Query::new();
    if let Some(p) = parsed.last("platform").filter(|p| !p.is_empty()) {
        let platform = Platform::parse(p).map_err(|e| Failure::general(format!("invalid platform: {e}")))?;
        query.push("platform", platform.json());
    }
    let image = &parsed.args[0];
    let api = cli.api()?;
    let body = api.get_body(&format!("/images/{image}/history"), &query, 64 << 20)?;
    let items = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let mut fmt = parsed.last("format").unwrap_or("").to_owned();
    if fmt.is_empty() {
        fmt = "table".to_owned();
    }
    if fmt == "table" {
        fmt = if parsed.bool("quiet") {
            "{{.ID}}".to_owned()
        } else if !human {
            "table {{.ID}}\t{{.CreatedAt}}\t{{.CreatedBy}}\t{{.Size}}\t{{.Comment}}".to_owned()
        } else {
            "table {{.ID}}\t{{.CreatedSince}}\t{{.CreatedBy}}\t{{.Size}}\t{{.Comment}}".to_owned()
        };
    }
    let trunc = !parsed.bool("no-trunc");
    let rows: Vec<Value> = items.as_list().iter().map(|h| history_context(h, trunc, human)).collect();
    let header = format::header(&[("ID", "IMAGE"), ("CreatedSince", "CREATED"), ("CreatedAt", "CREATED AT"), ("CreatedBy", "CREATED BY"), ("Size", "SIZE"), ("Comment", "COMMENT")]);
    format::write(cli, &fmt, &header, &rows)
}

/// 2000-01-01T00:00:00Z: an older creation time prints as `N/A`.
const EPOCH_2000: i64 = 946_684_800;

fn history_context(h: &Value, trunc: bool, human: bool) -> Value {
    let id = h.get("Id").map(|v| v.text().to_owned()).unwrap_or_default();
    let created = h.get("Created").and_then(Value::as_i64).unwrap_or(0);
    let created_at = rfc3339_local(created);
    let created_since = if !human {
        created_at.clone()
    } else if created <= EPOCH_2000 {
        "N/A".to_owned()
    } else {
        format::since(created)
    };
    let created_by = h.get("CreatedBy").map(Value::text).unwrap_or("").replace('\t', " ");
    let size = h.get("Size").and_then(Value::as_i64).unwrap_or(0);
    let fields = vec![
        ("ID", Value::Str(if trunc { format::truncate_id(&id) } else { id })),
        ("CreatedAt", Value::Str(created_at)),
        ("CreatedSince", Value::Str(created_since)),
        ("CreatedBy", Value::Str(if trunc { format::ellipsis(&created_by, 45) } else { created_by })),
        ("Size", Value::Str(if human { format::human_size_precision(size as f64, 3) } else { size.to_string() })),
        ("Comment", Value::str(h.get("Comment").map(Value::text).unwrap_or(""))),
    ];
    format::context("*image.historyContext", fields, Vec::new())
}

/// `time.Unix(secs, 0).Format(time.RFC3339)` in the local zone.
pub fn rfc3339_local(secs: i64) -> String {
    let full = format::local_time(secs);
    let mut parts = full.split(' ');
    let (date, clock, offset) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("+0000"));
    let zone = if offset == "+0000" { "Z".to_owned() } else { format!("{}:{}", &offset[..3], &offset[3..]) };
    format!("{date}T{clock}{zone}")
}

pub fn image_prune(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &IMAGE_PRUNE, args)? else { return Ok(()) };
    let filters = ps::filters_named(cli, &IMAGE_PRUNE, "--filter", &parsed.all("filter"))?;
    opts::require_command_version(cli, "image prune", "1.25")?;
    let all = parsed.bool("all");
    let mut filters = prune::with_config(cli, filters);
    prune::add(&mut filters, "dangling", if all { "false" } else { "true" });
    if !parsed.bool("force") && !opts::confirm(cli, if all { ALL_WARNING } else { DANGLING_WARNING })? {
        return Ok(());
    }
    let (space, output) = prune::run(cli, prune::Kind::Image, all, &filters).map_err(Failure::from)?;
    if !output.is_empty() {
        cli.out(&format!("{output}\n"))?;
    }
    cli.out(&prune::total(space))
}

const HISTORY_HELP: &str = "Show the history of an image

Aliases:
  {program} image history, {program} history

Options:
      --format string     Format output using a custom template:
                          'table':            Print output in table
                          format with column headers (default)
                          'table TEMPLATE':   Print output in table
                          format using the given Go template
                          'json':             Print in JSON format
                          'TEMPLATE':         Print output using the
                          given Go template.
                          Refer to https://docs.docker.com/go/formatting/
                          for more information about formatting output
                          with templates
  -H, --human             Print sizes and dates in human readable format
                          (default true)
      --no-trunc          Don't truncate output
      --platform string   Show history for the given platform. Formatted
                          as \"os[/arch[/variant]]\" (e.g., \"linux/amd64\")
  -q, --quiet             Only show image IDs
";

const HISTORY_HELP_OLD: &str = "Show the history of an image

Aliases:
  {program} image history, {program} history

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
  -H, --human           Print sizes and dates in human readable format
                        (default true)
      --no-trunc        Don't truncate output
  -q, --quiet           Only show image IDs
";

const IMAGE_PRUNE_HELP: &str = "Remove unused images

Options:
  -a, --all             Remove all unused images, not just dangling ones
      --filter filter   Provide filter values (e.g. \"until=<timestamp>\")
  -f, --force           Do not prompt for confirmation
";

const RMI_HELP: &str = "Remove one or more images

Aliases:
  {program} image rm, {program} image remove, {program} rmi

Options:
  -f, --force              Force removal of the image
      --no-prune           Do not delete untagged parents
      --platform strings   Remove only the given platform variant.
                           Formatted as \"os[/arch[/variant]]\" (e.g.,
                           \"linux/amd64\")
";

const RMI_HELP_OLD: &str = "Remove one or more images

Aliases:
  {program} image rm, {program} image remove, {program} rmi

Options:
  -f, --force      Force removal of the image
      --no-prune   Do not delete untagged parents
";

const TAG_HELP: &str = "Create a tag TARGET_IMAGE that refers to SOURCE_IMAGE

Aliases:
  {program} image tag, {program} tag
";
