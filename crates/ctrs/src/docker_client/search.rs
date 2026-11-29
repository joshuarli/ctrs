//! `search`: Docker's `cli/command/registry/search.go`. The engine asks the
//! registry (`GET /images/search`); the client sends the credentials the
//! selected store has for the term's registry and formats the results.

use super::api::Query;
use super::auth;
use super::flags::Spec;
use super::format;
use super::ps;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const SEARCH: CommandSpec = CommandSpec {
    path: "search",
    usage: "search [OPTIONS] TERM",
    help: "Search Docker Hub for images

Options:
  -f, --filter filter   Filter output based on conditions provided
      --format string   Pretty-print search using a Go template
      --limit int       Max number of search results
      --no-trunc        Don't truncate output
",
    flags: &[Spec::value("filter", Some('f'), "filter"), Spec::value("format", None, "string"), Spec::checked("limit", None, "int", check_limit), Spec::bool("no-trunc", None)],
    arity: Arity::Exactly(1),
    interspersed: true,
    older_help: None,
};

fn check_limit(value: &str) -> Result<(), String> {
    super::units::parse_int(value, 64).map(|_| ())
}

/// `splitReposSearchTerm`: the registry a term searches, Docker Hub's
/// credentials key for Docker Hub.
fn auth_key(term: &str) -> String {
    let domain = match term.split_once('/') {
        Some((first, _)) if first.contains(['.', ':']) || first == "localhost" => first,
        _ => "docker.io",
    };
    auth::auth_config_key(domain)
}

pub fn search(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &SEARCH, args)? else { return Ok(()) };
    let filters = ps::filters_named(cli, &SEARCH, "-f, --filter", &parsed.all("filter"))?;
    if filters.iter().any(|(name, _)| name == "is-automated") {
        cli.err("WARNING: the \"is-automated\" filter is deprecated, and searching for \"is-automated=true\" will not yield any results in future.\n")?;
    }
    let term = parsed.args[0].clone();
    let registry_auth = auth::get(cli, &auth_key(&term)).unwrap_or_default().header();
    let limit = parsed.last("limit").and_then(|l| super::units::parse_int(l, 64).ok()).unwrap_or(0);
    let mut query = Query::new();
    query.push("term", term);
    if limit > 0 {
        query.push("limit", limit.to_string());
    }
    if !filters.is_empty() {
        query.push("filters", ps::filters_json(&filters));
    }
    let api = cli.api()?;
    let mut response = api.request_with("GET", "/images/search", &query, &[("X-Registry-Auth".to_owned(), registry_auth)], super::transport::RequestBody::Empty).map_err(Failure::from)?;
    let body = response.body.read_to_end_limited(64 << 20).map_err(|e| Failure::from(super::api::ApiError::body(&e)))?;
    let (results, _) = super::value::decode(&body).map_err(|e| Failure::general(e.text()))?;
    let trunc = !parsed.bool("no-trunc");
    let rows: Vec<Value> = results.as_list().iter().map(|result| row(result, trunc)).collect();
    let fmt = match parsed.last("format").unwrap_or("") {
        "" | "table" => "table {{.Name}}\t{{.Description}}\t{{.StarCount}}\t{{.IsOfficial}}",
        f => f,
    };
    let header = format::header(&[("Name", "NAME"), ("Description", "DESCRIPTION"), ("StarCount", "STARS"), ("IsOfficial", "OFFICIAL")]);
    format::write(cli, fmt, &header, &rows)
}

/// A result as Docker's `searchContext` shows it: the description on one
/// line, cut to 45 columns unless `--no-trunc`; `IsOfficial` is `[OK]` or
/// empty in a template and `true` or `false` in JSON.
fn row(result: &Value, trunc: bool) -> Value {
    let text = |key: &str| result.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
    let mut description = text("description").replace(['\n', '\r'], " ");
    if trunc {
        description = format::ellipsis(&description, 45);
    }
    let stars = result.get("star_count").and_then(Value::as_i64).unwrap_or(0).to_string();
    let official = result.get("is_official").is_some_and(Value::truthy);
    let fields = vec![
        ("Name", Value::Str(text("name"))),
        ("Description", Value::Str(description.clone())),
        ("StarCount", Value::Str(stars.clone())),
        ("IsOfficial", Value::Str(if official { "[OK]".to_owned() } else { String::new() })),
    ];
    let json = Value::Map(vec![
        ("Description".to_owned(), Value::Str(description)),
        ("IsOfficial".to_owned(), Value::Str(official.to_string())),
        ("Name".to_owned(), Value::Str(text("name"))),
        ("StarCount".to_owned(), Value::Str(stars)),
    ]);
    Value::Object(std::rc::Rc::new(Object {
        type_name: "*registry.searchContext".to_owned(),
        fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        methods: Vec::new(),
        missing: Missing::Error,
        marshal: Marshal::SortedEscaped,
        json: Some(json),
        display: None,
        embedded: Vec::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_find_their_registry_as_docker_does() {
        assert_eq!(auth_key("alpine"), auth::INDEX_SERVER);
        assert_eq!(auth_key("library/alpine"), auth::INDEX_SERVER);
        assert_eq!(auth_key("docker.io/library/alpine"), auth::INDEX_SERVER);
        assert_eq!(auth_key("localhost/x"), "localhost");
        assert_eq!(auth_key("registry.c7.test:5000/x"), "registry.c7.test:5000");
        assert_eq!(auth_key("c7:x"), auth::INDEX_SERVER);
    }
}
