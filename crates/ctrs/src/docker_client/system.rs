//! `system df`, `events` (`system events`) and `system prune`: Docker's
//! `cli/command/system` and `formatter/disk_usage.go`.

use std::io::BufReader;
use std::io::Read;
use std::rc::Rc;

use super::api::Query;
use super::flags::Spec;
use super::format;
use super::images;
use super::opts;
use super::prune;
use super::prune::Kind;
use super::ps;
use super::streams::OnTerminate;
use super::streams::Signals;
use super::template::Options;
use super::template::Template;
use super::value::parse_json;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;
use super::volume;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const DF: CommandSpec = CommandSpec {
    path: "system df",
    usage: "system df [OPTIONS]",
    help: SYSTEM_DF_HELP,
    flags: &[Spec::value("format", None, "string"), Spec::bool("verbose", Some('v'))],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

const EVENTS_FLAGS: &[Spec] = &[Spec::value("filter", Some('f'), "filter"), Spec::value("format", None, "string"), Spec::value("since", None, "string"), Spec::value("until", None, "string")];
const EVENTS: CommandSpec = CommandSpec { path: "events", usage: "events [OPTIONS]", help: EVENTS_HELP, flags: EVENTS_FLAGS, arity: Arity::None, interspersed: true, older_help: None };
const SYSTEM_EVENTS: CommandSpec = CommandSpec { path: "system events", usage: "system events [OPTIONS]", help: EVENTS_HELP, flags: EVENTS_FLAGS, arity: Arity::None, interspersed: true, older_help: None };

const PRUNE: CommandSpec = CommandSpec {
    path: "system prune",
    usage: "system prune [OPTIONS]",
    help: SYSTEM_PRUNE_HELP,
    flags: &[Spec::bool("all", Some('a')), Spec::value("filter", None, "filter"), Spec::bool("force", Some('f')), Spec::bool("volumes", None)],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

/// One section of the disk usage summary.
struct Usage {
    kind: &'static str,
    total_count: i64,
    active: i64,
    size: i64,
    reclaimable: i64,
    items: Vec<Value>,
}

pub fn df(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &DF, args)? else { return Ok(()) };
    opts::require_command_version(cli, "system df", "1.25")?;
    let verbose = parsed.bool("verbose");
    let mut query = Query::new();
    if verbose {
        query.push("verbose", "1");
    }
    let api = cli.api()?;
    api.ping();
    let legacy = super::api::version_less(api.version(), "1.52");
    let body = api.get_body("/system/df", &query, 256 << 20)?;
    let du = parse_json(&body).map_err(|e| Failure::general(format!("retrieving disk usage: {}", e.0)))?;
    let sections = if legacy { legacy_usage(&du) } else { usage(&du, verbose) };
    let mut fmt = parsed.last("format").unwrap_or("").to_owned();
    if fmt.is_empty() {
        fmt = "table".to_owned();
    }
    if verbose {
        return verbose_write(cli, &fmt, &sections);
    }
    let fmt = match fmt.as_str() {
        "table" => "table {{.Type}}\t{{.TotalCount}}\t{{.Active}}\t{{.Size}}\t{{.Reclaimable}}".to_owned(),
        "raw" => "type: {{.Type}}\ntotal: {{.TotalCount}}\nactive: {{.Active}}\nsize: {{.Size}}\nreclaimable: {{.Reclaimable}}\n".to_owned(),
        _ => fmt,
    };
    let rows: Vec<Value> = sections.iter().map(summary_context).collect();
    let header = format::header(&[("Type", "TYPE"), ("TotalCount", "TOTAL"), ("Active", "ACTIVE"), ("Size", "SIZE"), ("Reclaimable", "RECLAIMABLE")]);
    format::write(cli, &fmt, &header, &rows)
}

fn int(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// API 1.52 and later: the engine's totals.
fn usage(du: &Value, verbose: bool) -> [Usage; 4] {
    let section = |key: &str, kind: &'static str| {
        let s = du.get(key);
        let get = |k: &str| s.map_or(0, |s| int(s, k));
        let items = if verbose { s.and_then(|s| s.get("Items")).map(Value::as_list).unwrap_or_default().to_vec() } else { Vec::new() };
        Usage { kind, total_count: get("TotalCount"), active: get("ActiveCount"), size: get("TotalSize"), reclaimable: get("Reclaimable"), items }
    };
    [section("ImageUsage", "Images"), section("ContainerUsage", "Containers"), section("VolumeUsage", "Local Volumes"), section("BuildCacheUsage", "Build Cache")]
}

/// Before API 1.52: totals worked out from the lists, as
/// `diskUsageResultFromLegacyAPI` does.
fn legacy_usage(du: &Value) -> [Usage; 4] {
    let list = |key: &str| du.get(key).map(Value::as_list).unwrap_or_default().to_vec();
    let images = list("Images");
    let mut image_usage = Usage { kind: "Images", total_count: images.len() as i64, active: 0, size: int(du, "LayersSize"), reclaimable: 0, items: images };
    for img in &image_usage.items {
        let (containers, size, shared) = (int(img, "Containers"), int(img, "Size"), int(img, "SharedSize"));
        if containers > 0 {
            image_usage.active += 1;
        } else if containers == 0 && size != -1 && shared != -1 {
            image_usage.reclaimable += size - shared;
        }
    }
    let containers = list("Containers");
    let mut container_usage = Usage { kind: "Containers", total_count: containers.len() as i64, active: 0, size: 0, reclaimable: 0, items: containers };
    let mut used = 0;
    for c in &container_usage.items {
        let size_rw = int(c, "SizeRw");
        container_usage.size += size_rw;
        if matches!(c.get("State").map(Value::text), Some("running" | "paused" | "restarting")) {
            container_usage.active += 1;
            used += size_rw;
        }
    }
    container_usage.reclaimable = container_usage.size - used;
    let volumes = list("Volumes");
    let mut volume_usage = Usage { kind: "Local Volumes", total_count: volumes.len() as i64, active: 0, size: 0, reclaimable: 0, items: volumes };
    let mut used = 0;
    for v in &volume_usage.items {
        if let Some(u) = v.get("UsageData").filter(|u| !matches!(u, Value::Nil)) {
            let (refs, size) = (int(u, "RefCount"), int(u, "Size"));
            if refs > 0 {
                volume_usage.active += 1;
                used += size;
            }
            if size > 0 {
                volume_usage.size += size;
            }
        }
    }
    volume_usage.reclaimable = volume_usage.size - used;
    let caches = list("BuildCache");
    let mut cache_usage = Usage { kind: "Build Cache", total_count: caches.len() as i64, active: 0, size: 0, reclaimable: 0, items: caches };
    let mut used = 0;
    for b in &cache_usage.items {
        let shared = b.get("Shared").is_some_and(Value::truthy);
        let size = int(b, "Size");
        if !shared {
            cache_usage.size += size;
        }
        if b.get("InUse").is_some_and(Value::truthy) {
            cache_usage.active += 1;
            if !shared {
                used += size;
            }
        }
    }
    cache_usage.reclaimable = cache_usage.size - used;
    [image_usage, container_usage, volume_usage, cache_usage]
}

fn summary_context(u: &Usage) -> Value {
    let human = |n: i64| format::human_size_precision(n as f64, 4);
    let reclaimable = if u.kind != "Build Cache" && u.size > 0 { format!("{} ({}%)", human(u.reclaimable), u.reclaimable * 100 / u.size) } else { human(u.reclaimable) };
    let type_name = match u.kind {
        "Images" => "*formatter.diskUsageImagesContext",
        "Containers" => "*formatter.diskUsageContainersContext",
        "Local Volumes" => "*formatter.diskUsageVolumesContext",
        _ => "*formatter.diskUsageBuilderContext",
    };
    let fields = vec![
        ("Type", Value::str(u.kind)),
        ("TotalCount", Value::Str(u.total_count.to_string())),
        ("Active", Value::Str(u.active.to_string())),
        ("Size", Value::Str(human(u.size))),
        ("Reclaimable", Value::Str(reclaimable)),
    ];
    format::context(type_name, fields, Vec::new())
}

/// `verboseWrite`: the lists, as four tables or through one template.
fn verbose_write(cli: &mut Cli, fmt: &str, sections: &[Usage; 4]) -> Result<(), Failure> {
    let trunc = format::is_table(fmt);
    let images: Vec<Value> = sections[0]
        .items
        .iter()
        .filter_map(|img| {
            let mut repo = "<none>".to_owned();
            let mut tag = "<none>".to_owned();
            let tags: Vec<&str> = img.get("RepoTags").map(Value::as_list).unwrap_or_default().iter().map(Value::text).collect();
            if !tags.is_empty() && !images::format_dangling(img) {
                let named = super::reference::Named::parse(tags[0]).ok()?;
                if let Some(t) = &named.tag {
                    repo = named.familiar_name();
                    tag = t.clone();
                }
            }
            Some(images::image_context(img, trunc, &repo, &tag, ""))
        })
        .collect();
    let containers: Vec<Value> = sections[1]
        .items
        .iter()
        .map(|c| {
            let mut c = c.clone();
            if let Value::Map(entries) = &mut c {
                entries.retain(|(k, _)| k != "SizeRootFs");
            }
            ps::container_context(&c, trunc)
        })
        .collect();
    let volumes: Vec<Value> = sections[2].items.iter().map(volume::volume_context).collect();
    let mut caches = sections[3].items.clone();
    caches.sort_by(|a, b| {
        let used = |v: &Value| v.get("LastUsedAt").filter(|t| !matches!(t, Value::Nil)).map(|t| t.text().to_owned());
        match (used(a), used(b)) {
            (None, None) => a.get("ID").map(Value::text).cmp(&b.get("ID").map(Value::text)),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.get("ID").map(Value::text).cmp(&b.get("ID").map(Value::text))),
        }
    });
    let caches: Vec<Value> = caches.iter().map(|c| cache_context(c, trunc)).collect();
    if fmt == "table" {
        cli.out("Images space usage:\n\n")?;
        format::write(cli, "table {{.Repository}}\t{{.Tag}}\t{{.ID}}\t{{.CreatedSince}}\t{{.Size}}\t{{.SharedSize}}\t{{.UniqueSize}}\t{{.Containers}}", &images::header(), &images)?;
        cli.out("\nContainers space usage:\n\n")?;
        format::write(cli, "table {{.ID}}\t{{.Image}}\t{{.Command}}\t{{.LocalVolumes}}\t{{.Size}}\t{{.RunningFor}}\t{{.Status}}\t{{.Names}}", &container_header(), &containers)?;
        cli.out("\nLocal Volumes space usage:\n\n")?;
        format::write(cli, "table {{.Name}}\t{{.Links}}\t{{.Size}}", &volume::volume_header(), &volumes)?;
        cli.out(&format!("\nBuild cache usage: {}\n\n", format::human_size_precision(sections[3].size as f64, 4)))?;
        return format::write(cli, "table {{.ID}}\t{{.CacheType}}\t{{.Size}}\t{{.CreatedSince}}\t{{.LastUsedSince}}\t{{.UsageCount}}\t{{.Shared}}", &cache_header(), &caches);
    }
    let source = if fmt == "raw" {
        concat!(
            "{{range .Images}}type: Image\nrepository: {{ .Repository }}\ntag: {{.Tag}}\ndigest: {{.Digest}}\nimage_id: {{.ID}}\ncreated_at: {{.CreatedAt}}\nvirtual_size: {{.Size}}\n\n{{end -}}\n",
            "{{range .Containers}}type: Container\ncontainer_id: {{.ID}}\nimage: {{.Image}}\ncommand: {{.Command}}\ncreated_at: {{.CreatedAt}}\nstate: {{- pad .State 1 0}}\nstatus: {{- pad .Status 1 0}}\nnames: {{.Names}}\nlabels: {{- pad .Labels 1 0}}\nports: {{- pad .Ports 1 0}}\nsize: {{.Size}}\n\n{{end -}}\n",
            "{{range .Volumes}}type: Volume\nname: {{.Name}}\\ndriver: {{.Driver}}\\n\n{{end -}}\n",
            "{{range .BuildCache}}type: Build Cache\nbuild_cache_id: {{.ID}}\nparent_id: {{.Parent}}\nbuild_cache_type: {{.CacheType}}\ndescription: {{.Description}}\ncreated_at: {{.CreatedAt}}\ncreated_since: {{.CreatedSince}}\nlast_used_at: {{.LastUsedAt}}\nlast_used_since: {{.LastUsedSince}}\nusage_count: {{.UsageCount}}\nin_use: {{.InUse}}\nshared: {{.Shared}}\n\n{{end -}}"
        )
        .to_owned()
    } else {
        format::template_string(fmt)
    };
    let tmpl = Template::parse("", &source).map_err(|e| Failure::general(format!("template parsing error: {e}")))?;
    let data = Value::Object(Rc::new(Object {
        type_name: "*formatter.diskUsageContext".to_owned(),
        fields: vec![("Images".to_owned(), Value::List(images)), ("Containers".to_owned(), Value::List(containers)), ("Volumes".to_owned(), Value::List(volumes)), ("BuildCache".to_owned(), Value::List(caches))],
        methods: Vec::new(),
        missing: Missing::Error,
        marshal: Marshal::Fields,
        json: None,
        display: None,
    }));
    let text = tmpl.execute(&data, Options::default()).map_err(|e| Failure::general(format!("template parsing error: {}", e.message)))?;
    cli.out(&text)
}

fn container_header() -> Value {
    format::header(&[
        ("ID", "CONTAINER ID"),
        ("Image", "IMAGE"),
        ("Command", "COMMAND"),
        ("CreatedAt", "CREATED AT"),
        ("RunningFor", "CREATED"),
        ("Ports", "PORTS"),
        ("State", "STATE"),
        ("Status", "STATUS"),
        ("Size", "SIZE"),
        ("Names", "NAMES"),
        ("Labels", "LABELS"),
        ("Mounts", "MOUNTS"),
        ("LocalVolumes", "LOCAL VOLUMES"),
        ("Networks", "NETWORKS"),
        ("Platform", "PLATFORM"),
    ])
}

fn cache_header() -> Value {
    format::header(&[
        ("ID", "CACHE ID"),
        ("Parent", "PARENT"),
        ("CacheType", "CACHE TYPE"),
        ("Size", "SIZE"),
        ("CreatedSince", "CREATED"),
        ("LastUsedSince", "LAST USED"),
        ("UsageCount", "USAGE"),
        ("InUse", "IN USE"),
        ("Shared", "SHARED"),
        ("Description", "DESCRIPTION"),
    ])
}

/// `formatter.buildCacheContext`.
fn cache_context(c: &Value, trunc: bool) -> Value {
    let text = |key: &str| c.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
    let in_use = c.get("InUse").is_some_and(Value::truthy);
    let id = text("ID");
    let id = if trunc { format::truncate_id(&id) } else { id };
    let parents: Vec<String> = c.get("Parents").map(Value::as_list).unwrap_or_default().iter().map(|p| p.text().to_owned()).collect();
    let parent = parents.join(", ");
    let created = text("CreatedAt");
    let last_used = c.get("LastUsedAt").filter(|t| !matches!(t, Value::Nil)).map(|t| t.text().to_owned());
    let since = |t: &str| unix_of(t).map_or(String::new(), format::since);
    let fields = vec![
        ("ID", Value::Str(if in_use { format!("{id}*") } else { id })),
        ("Parent", Value::Str(if trunc { format::truncate_id(&parent) } else { parent })),
        ("CacheType", Value::Str(text("Type"))),
        ("Description", Value::Str(text("Description"))),
        ("Size", Value::Str(format::human_size_precision(int(c, "Size") as f64, 3))),
        ("CreatedAt", Value::Str(opts::go_time_string(&created))),
        ("CreatedSince", Value::Str(since(&created))),
        ("LastUsedAt", Value::Str(last_used.as_deref().map(opts::go_time_string).unwrap_or_default())),
        ("LastUsedSince", Value::Str(last_used.as_deref().map(since).unwrap_or_default())),
        ("UsageCount", Value::Str(int(c, "UsageCount").to_string())),
        ("InUse", Value::Str(in_use.to_string())),
        ("Shared", Value::Str(c.get("Shared").is_some_and(Value::truthy).to_string())),
    ];
    format::context("*formatter.buildCacheContext", fields, Vec::new())
}


pub fn events(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_events(cli, &EVENTS, args)
}

pub fn system_events(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_events(cli, &SYSTEM_EVENTS, args)
}

fn run_events(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let filters = ps::filters(cli, spec, &parsed.all("filter"))?;
    let template = match parsed.last("format").unwrap_or("") {
        "" => None,
        f => {
            let source = if f == "json" { "{{json .}}" } else { f };
            let t = Template::parse("", source).map_err(|e| Failure::new(64, format!("Error parsing format: {e}")))?;
            t.execute(&event_value(&Value::Map(Vec::new())), Options::default()).map_err(|e| Failure::new(64, format!("Error parsing format: {}", e.message)))?;
            Some(t)
        }
    };
    let now = now_unix();
    let mut query = Query::new();
    for flag in ["since", "until"] {
        if let Some(v) = parsed.last(flag).filter(|v| !v.is_empty()) {
            query.push(flag, get_timestamp(v, now).map_err(Failure::general)?);
        }
    }
    if !filters.is_empty() {
        query.push("filters", ps::filters_json(&filters));
    }
    let headers = [("Accept".to_owned(), "application/jsonl".to_owned()), ("Accept".to_owned(), "application/x-ndjson;q=0.9".to_owned()), ("Accept".to_owned(), "application/json-seq;q=0.5".to_owned())];
    let api = cli.api()?;
    let response = api.request_with("GET", "/events", &query, &headers, super::transport::RequestBody::Empty)?;
    let json_seq = response.header("Content-Type").is_some_and(|t| t.starts_with("application/json-seq"));
    let reader: Box<dyn Read> = if json_seq { Box::new(RecordSeparators(response.body)) } else { Box::new(response.body) };
    let stream = serde_json::Deserializer::from_reader(BufReader::new(reader)).into_iter::<serde_json::Value>();
    for item in stream {
        let value = item.map_err(|e| Failure::general(if e.is_eof() || e.io_error_kind() == Some(std::io::ErrorKind::UnexpectedEof) { "unexpected EOF".to_owned() } else { e.to_string() }))?;
        let event = parse_json(value.to_string().as_bytes()).map_err(|e| Failure::general(e.0))?;
        let line = match &template {
            None => pretty_event(&event),
            Some(t) => {
                let text = t.execute(&event_value(&event), Options::default()).map_err(|e| Failure::general(e.message))?;
                format!("{text}\n")
            }
        };
        cli.out(&line)?;
    }
    Ok(())
}

/// Drops the record separators of an `application/json-seq` stream.
struct RecordSeparators<R>(R);

impl<R: Read> Read for RecordSeparators<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.0.read(buf)?;
            if n == 0 {
                return Ok(0);
            }
            let mut kept = 0;
            for i in 0..n {
                if buf[i] != 0x1e {
                    buf[kept] = buf[i];
                    kept += 1;
                }
            }
            if kept > 0 {
                return Ok(kept);
            }
        }
    }
}

/// `events.Message` as the templates see it.
fn event_value(e: &Value) -> Value {
    let actor = e.get("Actor");
    let attributes = match actor.and_then(|a| a.get("Attributes")) {
        Some(Value::Map(entries)) => Value::Map(entries.clone()),
        _ => Value::Map(Vec::new()),
    };
    let actor_id = actor.and_then(|a| a.get("ID")).map(|v| v.text().to_owned()).unwrap_or_default();
    let actor_value = Value::Object(Rc::new(Object { type_name: "events.Actor".to_owned(), fields: vec![("ID".to_owned(), Value::Str(actor_id)), ("Attributes".to_owned(), attributes)], methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: None, display: None }));
    let text = |key: &str| e.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
    let scope = text("scope");
    let time = int(e, "time");
    let time_nano = int(e, "timeNano");
    let mut json = vec![("Type".to_owned(), Value::Str(text("Type"))), ("Action".to_owned(), Value::Str(text("Action"))), ("Actor".to_owned(), actor_value.clone())];
    if !scope.is_empty() {
        json.push(("scope".to_owned(), Value::Str(scope.clone())));
    }
    if time != 0 {
        json.push(("time".to_owned(), Value::Int(time)));
    }
    if time_nano != 0 {
        json.push(("timeNano".to_owned(), Value::Int(time_nano)));
    }
    Value::Object(Rc::new(Object {
        type_name: "*events.Message".to_owned(),
        fields: vec![
            ("Type".to_owned(), Value::Str(text("Type"))),
            ("Action".to_owned(), Value::Str(text("Action"))),
            ("Actor".to_owned(), actor_value),
            ("Scope".to_owned(), Value::Str(scope)),
            ("Time".to_owned(), Value::Int(time)),
            ("TimeNano".to_owned(), Value::Int(time_nano)),
        ],
        methods: Vec::new(),
        missing: Missing::Error,
        marshal: Marshal::Fields,
        json: Some(Value::Map(json)),
        display: None,
    }))
}

/// `prettyPrintEvent`.
fn pretty_event(e: &Value) -> String {
    let mut out = String::new();
    let (time, time_nano) = (int(e, "time"), int(e, "timeNano"));
    if time_nano != 0 {
        out.push_str(&format!("{} ", rfc3339_nano_fixed(time_nano.div_euclid(1_000_000_000), time_nano.rem_euclid(1_000_000_000))));
    } else if time != 0 {
        out.push_str(&format!("{} ", rfc3339_nano_fixed(time, 0)));
    }
    let actor = e.get("Actor");
    let text = |v: Option<&Value>| v.map(|x| x.text().to_owned()).unwrap_or_default();
    out.push_str(&format!("{} {} {}", text(e.get("Type")), text(e.get("Action")), text(actor.and_then(|a| a.get("ID")))));
    let mut attrs = opts::string_map(actor.and_then(|a| a.get("Attributes")));
    if !attrs.is_empty() {
        attrs.sort();
        let joined: Vec<String> = attrs.iter().map(|(k, v)| format!("{k}={v}")).collect();
        out.push_str(&format!(" ({})", joined.join(", ")));
    }
    out.push('\n');
    out
}

/// `2006-01-02T15:04:05.000000000Z07:00` in the local zone.
fn rfc3339_nano_fixed(secs: i64, nanos: i64) -> String {
    let full = format::local_time(secs);
    let mut parts = full.split(' ');
    let (date, clock, offset) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("+0000"));
    let zone = if offset == "+0000" { "Z".to_owned() } else { format!("{}:{}", &offset[..3], &offset[3..]) };
    format!("{date}T{clock}.{nanos:09}{zone}")
}

fn now_unix() -> (i64, i64) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (d.as_secs() as i64, i64::from(d.subsec_nanos()))
}

/// The local zone's offset from UTC now, in seconds.
fn local_offset() -> i64 {
    let full = format::local_time(now_unix().0);
    let offset = full.split(' ').nth(2).unwrap_or("+0000");
    let sign = if offset.starts_with('-') { -1 } else { 1 };
    let digits = &offset[1..];
    let (h, m) = (digits.get(..2).and_then(|h| h.parse::<i64>().ok()).unwrap_or(0), digits.get(2..4).and_then(|m| m.parse::<i64>().ok()).unwrap_or(0));
    sign * (h * 3600 + m * 60)
}

/// moby's `timestamp.GetTimestamp`: a Go duration before now, an RFC 3339
/// date or time (in the local zone when it names none), or Unix seconds
/// passed through.
fn get_timestamp(value: &str, now: (i64, i64)) -> Result<String, String> {
    if value != "0"
        && let Some(nanos) = parse_duration(value)
    {
        let at = i128::from(now.0) * 1_000_000_000 + i128::from(now.1) - nanos;
        return Ok(at.div_euclid(1_000_000_000).to_string());
    }
    let in_location = !value.contains(['z', 'Z', '+']) && value.matches('-').count() != 3;
    let layout: &[&str] = if value.contains('.') {
        if in_location { &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", ".999999999"] } else { &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", ".999999999", "Z07:00"] }
    } else if value.contains('T') {
        let mut colons = value.matches(':').count();
        if !in_location && !value.contains(['z', 'Z']) && colons > 0 {
            colons -= 1;
        }
        match (in_location, colons) {
            (true, 0) => &["2006", "-", "01", "-", "02", "T", "15"],
            (true, 1) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04"],
            (true, _) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05"],
            (false, 0) => &["2006", "-", "01", "-", "02", "T", "15", "Z07:00"],
            (false, 1) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04", "Z07:00"],
            (false, _) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", "Z07:00"],
        }
    } else if in_location {
        &["2006", "-", "01", "-", "02"]
    } else {
        &["2006", "-", "01", "-", "02", "Z07:00"]
    };
    let offset = if in_location { local_offset() } else { 0 };
    match go_parse(value, layout, offset) {
        Ok((secs, nanos)) => Ok(format!("{secs}.{nanos:09}")),
        Err(e) => {
            if value.contains('-') {
                return Err(e);
            }
            let (s, n) = value.split_once('.').unwrap_or((value, "0"));
            if s.parse::<i64>().is_err() || n.parse::<i64>().is_err() {
                return Err(format!("failed to parse value as time or duration: {}", opts::go_quote(value)));
            }
            Ok(value.to_owned())
        }
    }
}

/// Go's `time.Parse` over a layout split into its elements, with Go's
/// errors: `(seconds, nanoseconds)`, `offset` seconds east of UTC unless
/// the value names a zone.
fn go_parse(value: &str, layout: &[&str], offset: i64) -> Result<(i64, i64), String> {
    let joined = layout.concat();
    let cannot = |rest: &str, element: &str| format!("parsing time {} as {}: cannot parse {} as {}", opts::go_quote(value), opts::go_quote(&joined), opts::go_quote(rest), opts::go_quote(element));
    let range = |what: &str| format!("parsing time {}: {what} out of range", opts::go_quote(value));
    let digits = |rest: &str, fixed: bool| -> Option<(i64, usize)> {
        let b = rest.as_bytes();
        if b.is_empty() || !b[0].is_ascii_digit() {
            return None;
        }
        if b.len() < 2 || !b[1].is_ascii_digit() {
            return if fixed { None } else { Some((i64::from(b[0] - b'0'), 1)) };
        }
        Some((i64::from(b[0] - b'0') * 10 + i64::from(b[1] - b'0'), 2))
    };
    let (mut year, mut month, mut day, mut hour, mut minute, mut second, mut nanos) = (0i64, 1i64, 1i64, 0i64, 0i64, 0i64, 0i64);
    let mut zone = offset;
    let mut rest = value;
    for (i, element) in layout.iter().enumerate() {
        match *element {
            "2006" => {
                if rest.len() < 4 || !rest.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
                    return Err(cannot(rest, element));
                }
                year = rest[..4].parse().unwrap_or(0);
                rest = &rest[4..];
            }
            "01" | "02" | "15" | "04" | "05" => {
                let Some((n, used)) = digits(rest, *element != "15") else { return Err(cannot(rest, element)) };
                rest = &rest[used..];
                match *element {
                    "01" if !(1..=12).contains(&n) => return Err(range("month")),
                    "01" => month = n,
                    "02" => day = n,
                    "15" if n > 23 => return Err(range("hour")),
                    "15" => hour = n,
                    "04" if n > 59 => return Err(range("minute")),
                    "04" => minute = n,
                    _ if n > 59 => return Err(range("second")),
                    _ => second = n,
                }
                let fraction_next = layout.get(i + 1) == Some(&".999999999");
                if *element == "05" && !fraction_next && rest.len() >= 2 && matches!(rest.as_bytes()[0], b'.' | b',') && rest.as_bytes()[1].is_ascii_digit() {
                    let end = 1 + rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                    nanos = fraction(&rest[1..end]);
                    rest = &rest[end..];
                }
            }
            ".999999999" => {
                if rest.len() >= 2 && matches!(rest.as_bytes()[0], b'.' | b',') && rest.as_bytes()[1].is_ascii_digit() {
                    let end = 1 + rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                    nanos = fraction(&rest[1..end]);
                    rest = &rest[end..];
                }
            }
            "Z07:00" => {
                if let Some(after) = rest.strip_prefix('Z') {
                    zone = 0;
                    rest = after;
                } else {
                    let b = rest.as_bytes();
                    let ok = b.len() >= 6 && matches!(b[0], b'+' | b'-') && b[3] == b':' && [1, 2, 4, 5].iter().all(|&j| b[j].is_ascii_digit());
                    if !ok {
                        return Err(cannot(rest, element));
                    }
                    let (h, m) = (rest[1..3].parse::<i64>().unwrap_or(0), rest[4..6].parse::<i64>().unwrap_or(0));
                    zone = if b[0] == b'-' { -(h * 3600 + m * 60) } else { h * 3600 + m * 60 };
                    rest = &rest[6..];
                }
            }
            literal => match rest.strip_prefix(literal) {
                Some(after) => rest = after,
                None => return Err(cannot(rest, literal)),
            },
        }
    }
    if !rest.is_empty() {
        return Err(format!("parsing time {}: extra text: {}", opts::go_quote(value), opts::go_quote(rest)));
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day < 1 || day > days_in {
        return Err(range("day"));
    }
    let days = days_from_civil(year, month, day);
    Ok((days * 86400 + hour * 3600 + minute * 60 + second - zone, nanos))
}

/// Up to nine digits of a fraction of a second, in nanoseconds.
fn fraction(digits: &str) -> i64 {
    let kept: String = digits.chars().take(9).collect();
    kept.parse::<i64>().unwrap_or(0) * 10i64.pow(9 - kept.len() as u32)
}

/// Go's `time.ParseDuration`, in nanoseconds.
fn parse_duration(text: &str) -> Option<i128> {
    let (negative, mut rest) = match text.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total: f64 = 0.0;
    while !rest.is_empty() {
        let num_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let number = &rest[..num_end];
        if number.is_empty() || number == "." {
            return None;
        }
        let value: f64 = number.parse().ok()?;
        rest = &rest[num_end..];
        let unit_end = rest.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        rest = &rest[unit_end..];
        let scale: f64 = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        total += value * scale;
    }
    let nanos = total as i128;
    Some(if negative { -nanos } else { nanos })
}

/// Seconds since the epoch of an RFC 3339 time the engine wrote.
fn unix_of(text: &str) -> Option<i64> {
    let layout: &[&str] = &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", ".999999999", "Z07:00"];
    go_parse(text, layout, 0).ok().map(|(secs, _)| secs)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn prune(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &PRUNE, args)? else { return Ok(()) };
    let filters = ps::filters_named(cli, &PRUNE, "--filter", &parsed.all("filter"))?;
    opts::require_command_version(cli, "system prune", "1.25")?;
    opts::require_version(cli, parsed.is_set("filter"), "filter", "1.28")?;
    let (all, volumes) = (parsed.bool("all"), parsed.bool("volumes"));
    let kinds: Vec<Kind> = prune::ORDER.into_iter().filter(|k| *k != Kind::Volume || volumes).collect();
    if volumes && filters.iter().any(|(n, _)| n == "until") {
        return Err(Failure::general("ERROR: The \"until\" filter is not supported with \"--volumes\""));
    }
    let warnings: Vec<&str> = kinds
        .iter()
        .map(|k| match k {
            Kind::Container => "all stopped containers",
            Kind::Network => "all networks not used by at least one container",
            Kind::Volume => "all anonymous volumes not used by at least one container",
            Kind::Image if all => "all images without at least one container associated to them",
            Kind::Image => "all dangling images",
            Kind::BuildCache if all => "all build cache",
            Kind::BuildCache => "unused build cache",
        })
        .collect();
    let merged = prune::with_config(cli, filters.clone());
    let mut shown: Vec<String> = Vec::new();
    for name in ["label", "label!", "until"] {
        if let Some((_, values)) = merged.iter().find(|(n, _)| n == name) {
            shown.extend(values.iter().map(|v| format!("{name}={v}")));
        }
    }
    shown.sort_by(|a, b| opts::natural_cmp(a, b));
    let mut message = "WARNING! This will remove:".to_owned();
    for w in &warnings {
        message.push_str(&format!("\n  - {w}"));
    }
    message.push('\n');
    if !shown.is_empty() {
        message.push_str("\n  Items to be pruned will be filtered with:");
        for f in &shown {
            message.push_str(&format!("\n  - {f}"));
        }
        message.push('\n');
    }
    message.push_str("\nAre you sure you want to continue?");
    if !parsed.bool("force") && !opts::confirm(cli, &message)? {
        return Ok(());
    }
    let mut space = 0u64;
    for kind in kinds {
        let mut f = prune::with_config(cli, filters.clone());
        if kind == Kind::Image {
            prune::add(&mut f, "dangling", if all { "false" } else { "true" });
        }
        let pruned = prune::run(cli, kind, all && kind != Kind::Volume, &f);
        let (reclaimed, output) = match pruned {
            Ok(r) => r,
            Err(super::api::ApiError::Status { status: 501, .. }) => continue,
            Err(e) => return Err(Failure::from(e)),
        };
        space += reclaimed;
        if !output.is_empty() {
            cli.out(&format!("{output}\n"))?;
        }
    }
    cli.out(&prune::total(space))
}

const EVENTS_HELP: &str = "Get real time events from the server

Aliases:
  {program} system events, {program} events

Options:
  -f, --filter filter   Filter output based on conditions provided
      --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
      --since string    Show all events created since timestamp
      --until string    Stream events until this timestamp
";

const SYSTEM_DF_HELP: &str = "Show docker disk usage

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
  -v, --verbose         Show detailed information on space usage
";

const SYSTEM_PRUNE_HELP: &str = "Remove unused data

Options:
  -a, --all             Remove all unused images not just dangling ones
      --filter filter   Provide filter values (e.g. \"label=<key>=<value>\")
  -f, --force           Do not prompt for confirmation
      --volumes         Prune anonymous volumes
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_read_as_moby_does() {
        let now = (1_800_000_000, 0);
        assert_eq!(get_timestamp("10m", now).unwrap(), "1799999400");
        assert_eq!(get_timestamp("1h30m", now).unwrap(), "1799994600");
        assert_eq!(get_timestamp("2026-11-29T04:41:57Z", now).unwrap(), "1795927317.000000000");
        assert_eq!(get_timestamp("2026-11-29T04:41:57.5+01:00", now).unwrap(), "1795923717.500000000");
        assert_eq!(get_timestamp("1795927317", now).unwrap(), "1795927317");
        assert_eq!(get_timestamp("1795927317.25", now).unwrap(), "1795927317.25");
        assert_eq!(get_timestamp("bogus", now).unwrap_err(), "failed to parse value as time or duration: \"bogus\"");
        assert_eq!(get_timestamp("c4-bogus", now).unwrap_err(), "parsing time \"c4-bogus\" as \"2006-01-02\": cannot parse \"c4-bogus\" as \"2006\"");
        assert_eq!(get_timestamp("2026-13-45", now).unwrap_err(), "parsing time \"2026-13-45\": month out of range");
        assert_eq!(get_timestamp("2026-02-30", now).unwrap_err(), "parsing time \"2026-02-30\": day out of range");
    }
}
