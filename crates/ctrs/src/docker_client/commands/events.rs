//! `events` and `system events`: Docker's `cli/command/system/events.go`
//! and moby's `Events`. The stream has no deadline; it ends when the
//! engine ends it (`--until`) or the user interrupts.

use std::io::BufRead;
use std::rc::Rc;

use super::super::api::Query;
use super::super::flags::Spec;
use super::super::ps;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::template::Options;
use super::super::template::Template;
use super::super::value::Marshal;
use super::super::value::Missing;
use super::super::value::Object;
use super::super::value::Value;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::help;
use super::units;

const FLAGS: &[Spec] = &[Spec::value("filter", Some('f'), "filter"), Spec::value("format", None, "string"), Spec::value("since", None, "string"), Spec::value("until", None, "string")];

const EVENTS: super::super::CommandSpec = super::super::CommandSpec { path: "events", usage: "events [OPTIONS]", help: help::EVENTS, flags: FLAGS, arity: Arity::None, interspersed: true, older_help: None };
const SYSTEM_EVENTS: super::super::CommandSpec = super::super::CommandSpec { path: "system events", usage: "system events [OPTIONS]", help: help::EVENTS, flags: FLAGS, arity: Arity::None, interspersed: true, older_help: None };

pub fn events(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_events(cli, &EVENTS, args)
}

pub fn system_events(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_events(cli, &SYSTEM_EVENTS, args)
}

/// An event as Docker's `events.Message` type: Go field names for
/// templates, and its JSON names and `omitempty` for `json`.
fn message(event: &serde_json::Value) -> Value {
    let text = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    let actor = event.get("Actor");
    let attributes: Vec<(String, Value)> = actor.and_then(|a| a.get("Attributes")).and_then(serde_json::Value::as_object).map(|m| m.iter().map(|(k, v)| (k.clone(), Value::Str(v.as_str().unwrap_or("").to_owned()))).collect()).unwrap_or_default();
    let attributes = Value::Map(attributes);
    let actor_value = Value::Object(Rc::new(Object {
        type_name: "events.Actor".to_owned(),
        fields: vec![("ID".to_owned(), Value::Str(text(actor.and_then(|a| a.get("ID"))))), ("Attributes".to_owned(), attributes)],
        methods: Vec::new(),
        missing: Missing::Error,
        marshal: Marshal::Fields,
        json: None,
        display: None,
    }));
    let int = |key: &str| event.get(key).and_then(serde_json::Value::as_i64).unwrap_or(0);
    let scope = text(event.get("scope"));
    let (time, time_nano) = (int("time"), int("timeNano"));
    let mut json = vec![("Type".to_owned(), Value::Str(text(event.get("Type")))), ("Action".to_owned(), Value::Str(text(event.get("Action")))), ("Actor".to_owned(), actor_value.clone())];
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
        type_name: "events.Message".to_owned(),
        fields: vec![
            ("Type".to_owned(), Value::Str(text(event.get("Type")))),
            ("Action".to_owned(), Value::Str(text(event.get("Action")))),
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

/// `prettyPrintEvent`: the local time to the nanosecond, the type, action
/// and actor, then the attributes sorted by name.
fn pretty(event: &serde_json::Value) -> String {
    let int = |key: &str| event.get(key).and_then(serde_json::Value::as_i64).unwrap_or(0);
    let text = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    let mut out = String::new();
    let nanos = if int("timeNano") != 0 { Some(int("timeNano")) } else if int("time") != 0 { Some(int("time") * 1_000_000_000) } else { None };
    if let Some(n) = nanos {
        out.push_str(&local_rfc3339_nano(n));
        out.push(' ');
    }
    let actor = event.get("Actor");
    out.push_str(&format!("{} {} {}", text(event.get("Type")), text(event.get("Action")), text(actor.and_then(|a| a.get("ID")))));
    if let Some(attrs) = actor.and_then(|a| a.get("Attributes")).and_then(serde_json::Value::as_object).filter(|m| !m.is_empty()) {
        let mut keys: Vec<&String> = attrs.keys().collect();
        keys.sort();
        let parts: Vec<String> = keys.iter().map(|k| format!("{k}={}", attrs[*k].as_str().unwrap_or(""))).collect();
        out.push_str(&format!(" ({})", parts.join(", ")));
    }
    out.push('\n');
    out
}

/// Go's `time.Format("2006-01-02T15:04:05.000000000Z07:00")` in the local zone.
pub fn local_rfc3339_nano(nanos: i64) -> String {
    let secs = nanos.div_euclid(1_000_000_000);
    let frac = nanos.rem_euclid(1_000_000_000);
    let offset = units::local_offset(secs);
    let t = (secs + i64::from(offset)) as libc::time_t;
    // SAFETY: tm is a plain C struct; all zeroes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: gmtime_r reads one time_t and writes one tm, both live here.
    unsafe { libc::gmtime_r(&t, &mut tm) };
    let zone = if offset == 0 { "Z".to_owned() } else { format!("{}{:02}:{:02}", if offset < 0 { '-' } else { '+' }, offset.abs() / 3600, offset.abs() % 3600 / 60) };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{frac:09}{zone}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn run_events(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let template = match parsed.last("format").unwrap_or("") {
        "" => None,
        format => {
            let text = if format == "json" { "{{json .}}" } else { format };
            let t = Template::parse("", text).map_err(|e| Failure::new(64, format!("Error parsing format: {e}")))?;
            t.execute(&message(&serde_json::json!({})), Options::default()).map_err(|e| Failure::new(64, format!("Error parsing format: {}", e.message)))?;
            Some(t)
        }
    };
    let filters = ps::filters(cli, spec, &parsed.all("filter"))?;
    let now = units::now_nanos();
    let offset = units::local_offset(now.div_euclid(1_000_000_000) as i64);
    let mut query = Query::new();
    for key in ["since", "until"] {
        if let Some(value) = parsed.last(key).filter(|v| !v.is_empty()) {
            query.push(key, units::get_timestamp(value, now, offset).map_err(Failure::general)?);
        }
    }
    if !filters.is_empty() {
        query.push("filters", ps::filters_json(&filters));
    }
    let response = cli.api()?.get("/events", &query)?;
    let mut reader = std::io::BufReader::new(response.body);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(Failure::general("unexpected EOF")),
            Err(e) => return Err(Failure::general(super::super::errno_text(&e))),
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        let event: serde_json::Value = serde_json::from_str(text.trim()).map_err(|e| Failure::general(e.to_string()))?;
        let printed = match &template {
            None => pretty(&event),
            Some(t) => {
                let mut out = t.execute(&message(&event), Options::default()).map_err(|e| Failure::general(e.message))?;
                out.push('\n');
                out
            }
        };
        cli.out(&printed)?;
    }
}
