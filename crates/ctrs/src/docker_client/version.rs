//! `version`: Docker's `cli/command/system/version.go`. The client section
//! describes `ctrs client` itself.

use super::api::Query;
use super::api::MAX_API_VERSION;
use super::flags::Spec;
use super::tabwriter::TabWriter;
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

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &SPEC, args)? else { return Ok(()) };
    if parsed.last("format").is_some_and(|f| !f.is_empty()) {
        return Err(Failure::general("ctrs client: version --format is not implemented yet"));
    }
    let context = cli.endpoint()?.context.clone();
    let api = cli.api()?;
    api.ping();
    let negotiated = api.version().to_owned();
    let server = api.get_body("/version", &Query::new(), 16 << 20).and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).map_err(|e| super::api::ApiError::Protocol(e.to_string())));
    let (os, arch) = go_os_arch();
    let mut text = format!("Client: ctrs\n Version:\t{}\n API version:\t{negotiated}", env!("CARGO_PKG_VERSION"));
    if negotiated != MAX_API_VERSION {
        text.push_str(&format!(" (downgraded from {MAX_API_VERSION})"));
    }
    text.push_str(&format!("\n OS/Arch:\t{os}/{arch}\n Context:\t{context}"));
    let result = match server {
        Ok(server) => {
            text.push_str(&server_section(&server));
            Ok(())
        }
        Err(e) => Err(Failure::from(e)),
    };
    text.push('\n');
    let mut writer = TabWriter::new(20, 1, b' ');
    writer.write(&text);
    cli.out_bytes(&writer.finish())?;
    result
}

fn server_section(server: &serde_json::Value) -> String {
    let text = |v: &serde_json::Value, key: &str| v.get(key).and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    let mut out = String::from("\n\nServer:");
    let platform = server.get("Platform").map(|p| text(p, "Name")).unwrap_or_default();
    if !platform.is_empty() {
        out.push(' ');
        out.push_str(&platform);
    }
    let mut components: Vec<serde_json::Value> = server.get("Components").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
    if !components.iter().any(|c| text(c, "Name") == "Engine") {
        components.push(serde_json::json!({
            "Name": "Engine",
            "Version": text(server, "Version"),
            "Details": {"ApiVersion": text(server, "ApiVersion"), "MinAPIVersion": text(server, "MinAPIVersion"), "Os": text(server, "Os"), "Arch": text(server, "Arch")},
        }));
    }
    for component in &components {
        let name = text(component, "Name");
        let details = component.get("Details").cloned().unwrap_or(serde_json::Value::Null);
        let detail = |key: &str| text(&details, key);
        out.push_str(&format!("\n {name}:"));
        if name == "Engine" {
            out.push_str(&format!(
                "\n  Version:\t{}\n  API version:\t{} (minimum version {})\n  Go version:\t{}\n  Git commit:\t{}\n  Built:\t{}\n  OS/Arch:\t{}/{}\n  Experimental:\t{}",
                text(component, "Version"),
                detail("ApiVersion"),
                detail("MinAPIVersion"),
                detail("GoVersion"),
                detail("GitCommit"),
                reformat_date(&detail("BuildTime")),
                detail("Os"),
                detail("Arch"),
                detail("Experimental"),
            ));
        } else {
            out.push_str(&format!("\n  Version:\t{}", text(component, "Version")));
            let mut keys: Vec<&String> = details.as_object().map(|m| m.keys().collect()).unwrap_or_default();
            keys.sort();
            for key in keys {
                out.push_str(&format!("\n  {key}:\t{}", detail(key)));
            }
        }
    }
    out
}

/// Docker's `reformatDate`: an RFC 3339 time in Go's ANSIC layout
/// (`Mon Jan _2 15:04:05 2006`), in the offset it was written with; any
/// other text unchanged.
pub fn reformat_date(text: &str) -> String {
    parse_rfc3339(text).map_or_else(|| text.to_owned(), |t| {
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let weekday = (days_from_civil(t.year, t.month, t.day) + 4).rem_euclid(7) as usize;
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

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
