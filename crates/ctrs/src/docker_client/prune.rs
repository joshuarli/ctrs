//! The prune runners `container`, `network`, `volume`, `image` and
//! `system prune` share: Docker's `cli/command/*/prune.go` behind its
//! `pruner` registry, in the registry's order.

use super::api::ApiError;
use super::api::Query;
use super::format;
use super::ps;
use super::value::parse_json;
use super::value::Value;
use super::Cli;

/// What a prune removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Container,
    Network,
    Volume,
    Image,
    BuildCache,
}

/// `pruner.List`'s order.
pub const ORDER: [Kind; 5] = [Kind::Container, Kind::Network, Kind::Volume, Kind::Image, Kind::BuildCache];

/// Docker's filter map: names sorted, each with its sorted values.
pub type Filters = Vec<(String, Vec<String>)>;

/// Adds a filter value, keeping both levels sorted.
pub fn add(filters: &mut Filters, name: &str, value: &str) {
    match filters.iter_mut().find(|(n, _)| n == name) {
        Some((_, values)) => {
            if !values.iter().any(|v| v == value) {
                values.push(value.to_owned());
                values.sort();
            }
        }
        None => {
            filters.push((name.to_owned(), vec![value.to_owned()]));
            filters.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }
}

/// `command.PruneFilters`: the flag's filters with `pruneFilters` from
/// `config.json`; a configured `label` gives way to a `label!` of the
/// same value, and the reverse.
pub fn with_config(cli: &Cli, mut filters: Filters) -> Filters {
    let configured: Vec<String> = match cli.config.document.get("pruneFilters") {
        Some(serde_json::Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    };
    for entry in configured {
        let Some((key, value)) = entry.split_once('=') else { continue };
        let has = |filters: &Filters, name: &str| filters.iter().any(|(n, vals)| n == name && vals.iter().any(|v| v == value));
        match key {
            "label" if has(&filters, "label!") => continue,
            "label!" if has(&filters, "label") => continue,
            _ => add(&mut filters, key, value),
        }
    }
    filters
}

/// The query of a prune request.
pub fn query(filters: &Filters) -> Query {
    let mut q = Query::new();
    if !filters.is_empty() {
        q.push("filters", ps::filters_json(filters));
    }
    q
}

/// Runs one prune: `(space reclaimed, the lines Docker prints)`.
pub fn run(cli: &mut Cli, kind: Kind, all: bool, filters: &Filters) -> Result<(u64, String), ApiError> {
    let path = match kind {
        Kind::Container => "/containers/prune",
        Kind::Network => "/networks/prune",
        Kind::Volume => "/volumes/prune",
        Kind::Image => "/images/prune",
        Kind::BuildCache => "/build/prune",
    };
    let mut q = query(filters);
    if kind == Kind::BuildCache && all {
        q.push("all", "1");
    }
    let api = cli.api().map_err(|f| ApiError::Connect(f.message))?;
    let mut response = api.request("POST", path, &q, super::transport::RequestBody::Empty)?;
    let body = response.body.read_to_end_limited(256 << 20).map_err(|e| ApiError::Protocol(decode_failure(kind, &e.to_string())))?;
    let report = parse_json(&body).map_err(|e| ApiError::Protocol(decode_failure(kind, &e.0)))?;
    let list = |key: &str| report.get(key).map(Value::as_list).unwrap_or_default().to_vec();
    let space = report.get("SpaceReclaimed").and_then(Value::as_i64).unwrap_or(0).max(0) as u64;
    let mut out = String::new();
    match kind {
        Kind::Container | Kind::Network | Kind::Volume => {
            let (key, title) = match kind {
                Kind::Container => ("ContainersDeleted", "Deleted Containers:"),
                Kind::Network => ("NetworksDeleted", "Deleted Networks:"),
                _ => ("VolumesDeleted", "Deleted Volumes:"),
            };
            let deleted = list(key);
            if !deleted.is_empty() {
                out.push_str(title);
                out.push('\n');
                for id in &deleted {
                    out.push_str(id.text());
                    out.push('\n');
                }
            }
            let space = if deleted.is_empty() || kind == Kind::Network { 0 } else { space };
            return Ok((space, out));
        }
        Kind::Image => {
            let deleted = list("ImagesDeleted");
            if !deleted.is_empty() {
                out.push_str("Deleted Images:\n");
                for item in &deleted {
                    let untagged = item.get("Untagged").map(Value::text).unwrap_or("");
                    if untagged.is_empty() {
                        out.push_str(&format!("deleted: {}\n", item.get("Deleted").map(Value::text).unwrap_or("")));
                    } else {
                        out.push_str(&format!("untagged: {untagged}\n"));
                    }
                }
            }
        }
        Kind::BuildCache => {
            let deleted = list("CachesDeleted");
            if !deleted.is_empty() {
                out.push_str("Deleted build cache objects:\n");
                for id in &deleted {
                    out.push_str(id.text());
                    out.push('\n');
                }
            }
        }
    }
    Ok((space, out))
}

/// The moby client's words for a prune report that broke off or did not
/// decode.
fn decode_failure(kind: Kind, error: &str) -> String {
    match kind {
        Kind::Container | Kind::Image => format!("Error retrieving disk usage: {error}"),
        Kind::BuildCache => format!("error retrieving disk usage: {error}"),
        Kind::Network => format!("Error retrieving network prune report: {error}"),
        Kind::Volume => format!("error retrieving volume prune report: {error}"),
    }
}

/// `Total reclaimed space: SIZE`.
pub fn total(space: u64) -> String {
    format!("Total reclaimed space: {}\n", format::human_size_precision(space as f64, 4))
}
