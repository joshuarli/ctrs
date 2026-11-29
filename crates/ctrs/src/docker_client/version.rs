//! `version`: Docker's `cli/command/system/version.go`. The client section
//! describes `ctrs client` itself.

use std::rc::Rc;

use super::api::ApiError;
use super::api::Query;
use super::api::MAX_API_VERSION;
use super::flags::Spec;
use super::gotypes;
use super::tabwriter::TabWriter;
use super::template::Options;
use super::template::Template;
use super::value::parse_json;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const SPEC: CommandSpec = CommandSpec {
    path: "version",
    usage: "version [OPTIONS]",
    help: "Show the Docker version information

Options:
  -f, --format string   Format output using a custom template:
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
",
    flags: &[Spec::value("format", Some('f'), "string")],
    arity: Arity::None,
    interspersed: true,
    older_help: None,
};

/// `runtime.GOOS` and `runtime.GOARCH` for this build.
pub fn go_os_arch() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    (os, arch)
}

/// The client half of `docker version` and `docker info`.
pub struct ClientVersion {
    pub version: String,
    pub git_commit: String,
    pub api_version: String,
    pub default_api_version: String,
    pub os: String,
    pub arch: String,
    pub context: String,
}

impl ClientVersion {
    pub fn new(context: &str, api_version: &str) -> Self {
        let (os, arch) = go_os_arch();
        ClientVersion { version: env!("CARGO_PKG_VERSION").to_owned(), git_commit: GIT_COMMIT.to_owned(), api_version: api_version.to_owned(), default_api_version: MAX_API_VERSION.to_owned(), os: os.to_owned(), arch: arch.to_owned(), context: context.to_owned() }
    }

    /// The Go `clientVersion` fields, for templates.
    pub fn fields(&self) -> Vec<(String, Value)> {
        vec![
            ("Platform".to_owned(), object("*system.platformInfo", vec![("Name", Value::str(PLATFORM))], None)),
            ("Version".to_owned(), Value::str(&self.version)),
            ("APIVersion".to_owned(), Value::str(&self.api_version)),
            ("DefaultAPIVersion".to_owned(), Value::str(&self.default_api_version)),
            ("GitCommit".to_owned(), Value::str(&self.git_commit)),
            ("GoVersion".to_owned(), Value::str("")),
            ("Os".to_owned(), Value::str(&self.os)),
            ("Arch".to_owned(), Value::str(&self.arch)),
            ("BuildTime".to_owned(), Value::str("")),
            ("Context".to_owned(), Value::str(&self.context)),
        ]
    }

    /// The JSON fields, with Go's `omitempty`.
    pub fn json_fields(&self) -> Vec<(String, Value)> {
        let mut out = vec![("Platform".to_owned(), Value::Map(vec![("Name".to_owned(), Value::str(PLATFORM))])), ("Version".to_owned(), Value::str(&self.version))];
        if !self.api_version.is_empty() {
            out.push(("ApiVersion".to_owned(), Value::str(&self.api_version)));
        }
        out.push(("DefaultAPIVersion".to_owned(), Value::str(&self.default_api_version)));
        if !self.git_commit.is_empty() {
            out.push(("GitCommit".to_owned(), Value::str(&self.git_commit)));
        }
        out.push(("Os".to_owned(), Value::str(&self.os)));
        out.push(("Arch".to_owned(), Value::str(&self.arch)));
        out.push(("Context".to_owned(), Value::str(&self.context)));
        out
    }
}

/// The client's platform name, where Docker prints its edition.
pub const PLATFORM: &str = "ctrs";

/// The source revision the client was built from, where Docker prints its
/// `GITCOMMIT`; empty for a build outside a Git checkout.
pub const GIT_COMMIT: &str = env!("CTRS_GIT_COMMIT");

/// A Go struct value for templates, with an optional JSON view.
pub fn object(type_name: &str, fields: Vec<(&str, Value)>, json: Option<Value>) -> Value {
    Value::Object(Rc::new(Object { type_name: type_name.to_owned(), fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(), methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json, display: None, embedded: Vec::new() }))
}

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &SPEC, args)? else { return Ok(()) };
    let format = parsed.last("format").unwrap_or("").to_owned();
    let template = match format.as_str() {
        "" => None,
        "json" => Some(parse_template("{{json .}}")?),
        other => Some(parse_template(other)?),
    };
    let context = cli.endpoint()?.context.clone();
    let api = cli.api()?;
    api.ping();
    let client = ClientVersion::new(&context, api.version());
    let server = api.get_body("/version", &Query::new(), 16 << 20).and_then(|body| parse_json(&body).map_err(|e| ApiError::Protocol(e.0)));
    let (server, error) = match server {
        Ok(server) => (Some(server), None),
        Err(e) => (None, Some(Failure::from(e))),
    };
    let mut writer = TabWriter::new(20, 1, b' ');
    let mut failure = error;
    match template {
        None => {
            writer.write(&default_text(&client, server.as_ref()));
            writer.write("\n");
        }
        Some(template) => {
            let data = version_value(&client, server.as_ref());
            match template.execute(&data, Options::default()) {
                Ok(text) => writer.write(&text),
                Err(e) => {
                    writer.write(&e.partial);
                    if failure.is_none() {
                        failure = Some(Failure::general(e.message));
                    }
                }
            }
            writer.write("\n");
        }
    }
    cli.out_bytes(&writer.finish())?;
    failure.map_or(Ok(()), Err)
}

fn parse_template(text: &str) -> Result<Template, Failure> {
    Template::parse("version", text).map_err(|e| Failure::new(64, format!("template parsing error: {e}")))
}

fn default_text(client: &ClientVersion, server: Option<&Value>) -> String {
    let mut text = format!("Client: {PLATFORM}\n Version:\t{}\n API version:\t{}", client.version, client.api_version);
    if client.api_version != client.default_api_version {
        text.push_str(&format!(" (downgraded from {})", client.default_api_version));
    }
    text.push_str(&format!("\n Git commit:\t{}\n OS/Arch:\t{}/{}\n Context:\t{}", client.git_commit, client.os, client.arch, client.context));
    if let Some(server) = server {
        let (platform, list) = components(server);
        text.push_str(&server_section(&platform, &list));
    }
    text
}

/// The server's components, with an `Engine` made from the top-level
/// fields when the server lists none, and its build time reformatted.
struct Component {
    name: String,
    version: String,
    details: Vec<(String, String)>,
}

fn components(server: &Value) -> (String, Vec<Component>) {
    let platform = server.get("Platform").and_then(|p| p.get("Name")).map(|n| n.text().to_owned()).unwrap_or_default();
    let mut out = Vec::new();
    for c in server.get("Components").map(Value::as_list).unwrap_or_default() {
        let name = c.get("Name").map(|v| v.text().to_owned()).unwrap_or_default();
        let version = c.get("Version").map(|v| v.text().to_owned()).unwrap_or_default();
        let mut details: Vec<(String, String)> = match c.get("Details") {
            Some(Value::Map(entries)) => entries.iter().map(|(k, v)| (k.clone(), v.text().to_owned())).collect(),
            _ => Vec::new(),
        };
        if name == "Engine" {
            for (k, v) in &mut details {
                if k == "BuildTime" {
                    *v = reformat_date(v);
                }
            }
        }
        out.push(Component { name, version, details });
    }
    if !out.iter().any(|c| c.name == "Engine") {
        let text = |key: &str| server.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
        out.push(Component { name: "Engine".to_owned(), version: text("Version"), details: vec![("ApiVersion".to_owned(), text("ApiVersion")), ("MinAPIVersion".to_owned(), text("MinAPIVersion")), ("Os".to_owned(), text("Os")), ("Arch".to_owned(), text("Arch"))] });
    }
    (platform, out)
}

fn server_section(platform: &str, components: &[Component]) -> String {
    let mut out = String::from("\n\nServer:");
    if !platform.is_empty() {
        out.push(' ');
        out.push_str(platform);
    }
    for Component { name, version, details } in components {
        let detail = |key: &str| details.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("");
        out.push_str(&format!("\n {name}:"));
        if name == "Engine" {
            out.push_str(&format!(
                "\n  Version:\t{version}\n  API version:\t{} (minimum version {})\n  Go version:\t{}\n  Git commit:\t{}\n  Built:\t{}\n  OS/Arch:\t{}/{}\n  Experimental:\t{}",
                detail("ApiVersion"),
                detail("MinAPIVersion"),
                detail("GoVersion"),
                detail("GitCommit"),
                detail("BuildTime"),
                detail("Os"),
                detail("Arch"),
                detail("Experimental"),
            ));
        } else {
            out.push_str(&format!("\n  Version:\t{version}"));
            let mut keys: Vec<&(String, String)> = details.iter().collect();
            keys.sort();
            for (k, v) in keys {
                out.push_str(&format!("\n  {k}:\t{v}"));
            }
        }
    }
    out
}

/// Docker's `versionInfo` for `--format`.
fn version_value(client: &ClientVersion, server: Option<&Value>) -> Value {
    let client_value = object("system.clientVersion", client.fields().iter().map(|(k, v)| (k.as_str(), v.clone())).collect(), Some(Value::Map(client.json_fields())));
    let server_value = server.map_or(Value::Nil, |server| {
        let text = |key: &str| server.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
        let (platform, comps) = components(server);
        let engine = comps.iter().find(|c| c.name == "Engine");
        let engine_detail = |key: &str| engine.and_then(|c| c.details.iter().find(|(k, _)| k == key)).map(|(_, v)| v.clone()).unwrap_or_default();
        let raw_build_time = server.get("Components").map(Value::as_list).unwrap_or_default().iter().find(|c| c.get("Name").map(Value::text) == Some("Engine")).and_then(|c| c.get("Details")).and_then(|d| d.get("BuildTime")).map(|v| v.text().to_owned()).unwrap_or_default();
        let experimental = engine_detail("Experimental") == "true" || engine_detail("Experimental") == "1";
        let component_values: Vec<Value> = comps
            .iter()
            .map(|Component { name, version, details }| {
                let details = Value::Map(details.iter().map(|(k, v)| (k.clone(), Value::str(v))).collect());
                let mut json = vec![("Name".to_owned(), Value::str(name)), ("Version".to_owned(), Value::str(version))];
                if !matches!(&details, Value::Map(d) if d.is_empty()) {
                    json.push(("Details".to_owned(), details.clone()));
                }
                object("system.ComponentVersion", vec![("Name", Value::str(name)), ("Version", Value::str(version)), ("Details", details)], Some(Value::Map(json)))
            })
            .collect();
        let fields = vec![
            ("Platform", object("client.PlatformInfo", vec![("Name", Value::str(&platform))], None)),
            ("Version", Value::str(text("Version"))),
            ("APIVersion", Value::str(text("ApiVersion"))),
            ("MinAPIVersion", Value::str(text("MinAPIVersion"))),
            ("Os", Value::str(text("Os"))),
            ("Arch", Value::str(text("Arch"))),
            ("Components", Value::List(component_values.clone())),
            ("GitCommit", Value::str(engine_detail("GitCommit"))),
            ("GoVersion", Value::str(engine_detail("GoVersion"))),
            ("KernelVersion", Value::str(engine_detail("KernelVersion"))),
            ("Experimental", Value::Bool(experimental)),
            ("BuildTime", Value::str(&raw_build_time)),
        ];
        let mut json = vec![
            ("Platform".to_owned(), Value::Map(vec![("Name".to_owned(), Value::str(&platform))])),
            ("Version".to_owned(), Value::str(text("Version"))),
            ("ApiVersion".to_owned(), Value::str(text("ApiVersion"))),
        ];
        let mut optional = |key: &str, value: String| {
            if !value.is_empty() {
                json.push((key.to_owned(), Value::Str(value)));
            }
        };
        optional("MinAPIVersion", text("MinAPIVersion"));
        let mut json = json;
        json.push(("Os".to_owned(), Value::str(text("Os"))));
        json.push(("Arch".to_owned(), Value::str(text("Arch"))));
        if !component_values.is_empty() {
            json.push(("Components".to_owned(), Value::List(component_values)));
        }
        for (key, value) in [("GitCommit", engine_detail("GitCommit")), ("GoVersion", engine_detail("GoVersion")), ("KernelVersion", engine_detail("KernelVersion"))] {
            if !value.is_empty() {
                json.push((key.to_owned(), Value::Str(value)));
            }
        }
        if experimental {
            json.push(("Experimental".to_owned(), Value::Bool(true)));
        }
        if !raw_build_time.is_empty() {
            json.push(("BuildTime".to_owned(), Value::Str(raw_build_time)));
        }
        object("*system.serverVersion", fields, Some(Value::Map(json)))
    });
    let json = Value::Map(vec![("Client".to_owned(), Value::Map(client.json_fields())), ("Server".to_owned(), server_value.clone())]);
    object(gotypes::TYPES[gotypes::VERSION_INFO as usize].name, vec![("Client", client_value), ("Server", server_value)], Some(json))
}

/// Docker's `reformatDate`: an RFC 3339 time in Go's ANSIC layout
/// (`Mon Jan _2 15:04:05 2006`), in the offset it was written with; any
/// other text unchanged.
pub fn reformat_date(text: &str) -> String {
    parse_rfc3339(text).map_or_else(|| text.to_owned(), |t| {
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let weekday = (super::units::days_from_civil(t.year, i64::from(t.month), i64::from(t.day)) + 4).rem_euclid(7) as usize;
        format!("{} {} {:>2} {:02}:{:02}:{:02} {}", DAYS[weekday], MONTHS[t.month as usize - 1], t.day, t.hour, t.minute, t.second, t.year)
    })
}

struct Civil {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

fn parse_rfc3339(text: &str) -> Option<Civil> {
    let b = text.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<u32> { text.get(range)?.parse().ok() };
    let civil = Civil { year: i64::from(num(0..4)?), month: num(5..7)?, day: num(8..10)?, hour: num(11..13)?, minute: num(14..16)?, second: num(17..19)? };
    let mut rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &frac[digits..];
    }
    let zone_ok = rest == "Z" || rest == "z" || (rest.len() == 6 && matches!(rest.as_bytes()[0], b'+' | b'-') && rest.as_bytes()[3] == b':');
    let valid = zone_ok && (1..=12).contains(&civil.month) && (1..=31).contains(&civil.day) && civil.hour < 24 && civil.minute < 60 && civil.second < 60;
    valid.then_some(civil)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_times_print_in_ansic() {
        assert_eq!(reformat_date("2026-11-13T13:30:47.000000000+00:00"), "Fri Nov 13 13:30:47 2026");
        assert_eq!(reformat_date("2025-02-01T01:02:03Z"), "Sat Feb  1 01:02:03 2025");
        assert_eq!(reformat_date("not a date"), "not a date");
    }
}
