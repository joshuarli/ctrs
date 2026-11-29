//! The Docker CLI's formatter (`cli/command/formatter`): `--format` values,
//! table output, and the display helpers of `go-units`,
//! `distribution/reference` and `stringid` the list commands use.

use std::rc::Rc;

use super::tabwriter::TabWriter;
use super::template::Funcs;
use super::template::Options;
use super::template::Template;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;
use super::Cli;
use super::Failure;

/// `Format.templateString`: `json` is `{{json .}}`; a `table` prefix is
/// dropped; `\t` and `\n` written as two characters become tab and newline.
pub fn template_string(format: &str) -> String {
    match format {
        "table" => return String::new(),
        "json" => return "{{json .}}".to_owned(),
        _ => {}
    }
    let out = format.strip_prefix("table").unwrap_or(format);
    out.trim_matches(' ').replace("\\t", "\t").replace("\\n", "\n")
}

pub fn is_table(format: &str) -> bool {
    format.starts_with("table")
}

/// A table header: a Go map of column titles, whose `Label` method titles
/// a label column after the last dot of its key.
pub fn header(columns: &[(&str, &str)]) -> Value {
    let mut fields: Vec<(String, Value)> = columns.iter().map(|(k, v)| ((*k).to_owned(), Value::str(*v))).collect();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    let label: super::value::Method = Rc::new(|args: &[Value]| {
        let name = args.first().map(|a| a.text().to_owned()).unwrap_or_default();
        let last = name.rsplit('.').next().unwrap_or("").replace(['-', '_'], " ");
        Ok(Value::Str(last))
    });
    Value::Object(Rc::new(Object { type_name: "formatter.SubHeaderContext".to_owned(), fields, methods: vec![("Label".to_owned(), label)], missing: Missing::NoValue, marshal: Marshal::Fields, json: None, display: None }))
}

/// `formatter.Context.Write`: every row through the template, then, for a
/// table format, the header and rows through a tabwriter.
pub fn write(cli: &mut Cli, format: &str, header: &Value, rows: &[Value]) -> Result<(), Failure> {
    let bytes = render(format, header, rows)?;
    cli.out_bytes(&bytes)
}

/// What [`write`] prints, for a caller that frames it (`stats`).
pub fn render(format: &str, header: &Value, rows: &[Value]) -> Result<Vec<u8>, Failure> {
    let tmpl = Template::parse("", &template_string(format)).map_err(|e| Failure::general(format!("template parsing error: {e}")))?;
    let mut buffer = String::new();
    for row in rows {
        match tmpl.execute(row, Options::default()) {
            Ok(text) => buffer.push_str(&text),
            Err(e) => return Err(Failure::general(format!("template parsing error: {}", e.message))),
        }
        buffer.push('\n');
    }
    if !is_table(format) {
        return Ok(buffer.into_bytes());
    }
    let head = match tmpl.execute(header, Options { missing_key_error: false, funcs: Funcs::Header }) {
        Ok(text) => text,
        Err(e) => e.partial,
    };
    let mut writer = TabWriter::new(10, 3, b' ');
    writer.write(&head);
    writer.write("\n");
    writer.write(&buffer);
    Ok(writer.finish())
}

/// A formatter context: zero-argument methods as fields, encoded by `json`
/// as Docker's `MarshalJSON` does.
pub fn context(type_name: &str, fields: Vec<(&str, Value)>, methods: Vec<(&str, super::value::Method)>) -> Value {
    Value::Object(Rc::new(Object {
        type_name: type_name.to_owned(),
        fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        methods: methods.into_iter().map(|(k, m)| (k.to_owned(), m)).collect(),
        missing: Missing::Error,
        marshal: Marshal::SortedEscaped,
        json: None,
        display: None,
    }))
}

/// `stringid.TruncateID`: the part after any `algorithm:` prefix, cut to
/// 12 characters.
pub fn truncate_id(id: &str) -> String {
    let id = id.split_once(':').map_or(id, |(_, rest)| rest);
    id.chars().take(12).collect()
}

/// `formatter.Ellipsis`: cut to a display width, ending in `…`.
pub fn ellipsis(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if max == 1 {
        return chars.first().map(char::to_string).unwrap_or_default();
    }
    let width: Vec<usize> = chars.iter().map(|c| super::tabwriter::display_width(&c.to_string())).collect();
    if width.iter().sum::<usize>() <= max {
        return s.to_owned();
    }
    let mut used = 0;
    let mut out = String::new();
    for (c, w) in chars.iter().zip(width) {
        if used + w > max - 1 {
            break;
        }
        used += w;
        out.push(*c);
    }
    out.push('…');
    out
}

/// `units.HumanDuration`.
pub fn human_duration(seconds: f64) -> String {
    let s = seconds as i64;
    if s < 1 {
        return "Less than a second".to_owned();
    }
    if s == 1 {
        return "1 second".to_owned();
    }
    if s < 60 {
        return format!("{s} seconds");
    }
    let minutes = (seconds / 60.0) as i64;
    if minutes == 1 {
        return "About a minute".to_owned();
    }
    if minutes < 60 {
        return format!("{minutes} minutes");
    }
    let hours = (seconds / 3600.0 + 0.5) as i64;
    if hours == 1 {
        return "About an hour".to_owned();
    }
    if hours < 48 {
        return format!("{hours} hours");
    }
    if hours < 24 * 7 * 2 {
        return format!("{} days", hours / 24);
    }
    if hours < 24 * 30 * 2 {
        return format!("{} weeks", hours / 24 / 7);
    }
    if hours < 24 * 365 * 2 {
        return format!("{} months", hours / 24 / 30);
    }
    format!("{} years", (seconds / 3600.0) as i64 / 24 / 365)
}

/// How long ago a Unix time was, as Docker's list commands print it.
pub fn since(unix: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    format!("{} ago", human_duration(now - unix as f64))
}

/// `units.HumanSizeWithPrecision`: decimal units.
pub fn human_size_precision(size: f64, precision: usize) -> String {
    const UNITS: [&str; 9] = ["B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"];
    let (value, unit) = scale(size, 1000.0, &UNITS);
    format!("{}{unit}", super::value::format_g_precision(value, precision))
}

/// `units.BytesSize`: binary units, four significant digits.
pub fn bytes_size(size: f64) -> String {
    const UNITS: [&str; 9] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB", "YiB"];
    let (value, unit) = scale(size, 1024.0, &UNITS);
    format!("{}{unit}", super::value::format_g_precision(value, 4))
}

fn scale<'u>(mut size: f64, base: f64, units: &[&'u str]) -> (f64, &'u str) {
    let mut i = 0;
    while size >= base && i < units.len() - 1 {
        size /= base;
        i += 1;
    }
    (size, units[i])
}

/// Go's `time.Unix(secs, 0).String()` in the local zone:
/// `2006-01-02 15:04:05 -0700 MST`.
pub fn local_time(secs: i64) -> String {
    let t: libc::time_t = secs as libc::time_t;
    // SAFETY: `tm` is plain integers and a pointer, for which all-zero bits
    // are valid; localtime_r fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live, exclusively borrowed locals;
    // localtime_r is the reentrant form and keeps no reference to them.
    let filled = unsafe { libc::localtime_r(&t, &mut tm) };
    if filled.is_null() {
        return format!("{secs}");
    }
    let offset = tm.tm_gmtoff;
    let zone = if tm.tm_zone.is_null() {
        String::new()
    } else {
        // SAFETY: tm_zone points at a NUL-terminated abbreviation owned by
        // the C library's zone data, which outlives this call.
        unsafe { std::ffi::CStr::from_ptr(tm.tm_zone) }.to_string_lossy().into_owned()
    };
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    let zone = if zone.is_empty() || zone.starts_with(['+', '-']) {
        if abs % 3600 == 0 { format!("{sign}{:02}", abs / 3600) } else { format!("{sign}{:02}{:02}", abs / 3600, abs % 3600 / 60) }
    } else {
        zone
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {sign}{:02}{:02} {zone}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        abs / 3600,
        abs % 3600 / 60
    )
}

/// A parsed image reference, as `reference.ParseNormalizedNamed` reads it.
#[derive(Debug, PartialEq, Eq)]
pub struct Reference {
    pub domain: String,
    pub path: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl Reference {
    pub fn parse(s: &str) -> Option<Reference> {
        if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let (rest, digest) = match s.split_once('@') {
            Some((name, digest)) => (name, Some(digest.to_owned())),
            None => (s, None),
        };
        let slash = rest.rfind('/').map_or(0, |i| i + 1);
        let (name, tag) = match rest[slash..].rfind(':') {
            Some(i) => (&rest[..slash + i], Some(rest[slash + i + 1..].to_owned())),
            None => (rest, None),
        };
        if name.is_empty() || tag.as_deref() == Some("") {
            return None;
        }
        let (domain, path) = match name.split_once('/') {
            Some((first, remainder)) if first.contains(['.', ':']) || first == "localhost" || first.bytes().any(|b| b.is_ascii_uppercase()) => (first.to_owned(), remainder.to_owned()),
            _ => ("docker.io".to_owned(), name.to_owned()),
        };
        let path = if domain == "docker.io" && !path.contains('/') { format!("library/{path}") } else { path };
        let valid_path = path.split('/').all(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')));
        valid_path.then_some(Reference { domain, path, tag, digest })
    }

    /// `reference.FamiliarName`.
    pub fn familiar_name(&self) -> String {
        if self.domain == "docker.io" {
            match self.path.strip_prefix("library/") {
                Some(rest) if !rest.contains('/') => rest.to_owned(),
                _ => self.path.clone(),
            }
        } else {
            format!("{}/{}", self.domain, self.path)
        }
    }

    /// `reference.FamiliarString`.
    pub fn familiar_string(&self) -> String {
        let mut out = self.familiar_name();
        if let Some(tag) = &self.tag {
            out.push(':');
            out.push_str(tag);
        }
        if let Some(digest) = &self.digest {
            out.push('@');
            out.push_str(digest);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_helpers_match_go_units_and_formatter() {
        assert_eq!(truncate_id("sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1"), "4bcff63911fc");
        assert_eq!(ellipsis("/usr/bin/buildkitd-something", 20), "/usr/bin/buildkitd-…");
        assert_eq!(ellipsis("short", 20), "short");
        assert_eq!(human_duration(0.4), "Less than a second");
        assert_eq!(human_duration(90.0), "About a minute");
        assert_eq!(human_duration(3.0 * 86400.0), "3 days");
        assert_eq!(human_size_precision(12_800_000.0, 3), "12.8MB");
        assert_eq!(human_size_precision(0.0, 3), "0B");
        assert_eq!(bytes_size(8_317_386_752.0), "7.746GiB");
        assert_eq!(template_string("table {{.ID}}\\t{{.Names}} "), "{{.ID}}\t{{.Names}}");
    }

    #[test]
    fn references_familiarize_as_docker_does() {
        let r = Reference::parse("alpine@sha256:abc").unwrap();
        assert_eq!((r.familiar_name(), r.digest.as_deref()), ("alpine".to_owned(), Some("sha256:abc")));
        assert_eq!(Reference::parse("docker.io/library/alpine:3.22").unwrap().familiar_string(), "alpine:3.22");
        assert_eq!(Reference::parse("localhost:5000/app:1").unwrap().familiar_string(), "localhost:5000/app:1");
        assert_eq!(Reference::parse("moby/buildkit:buildx-stable-1").unwrap().familiar_name(), "moby/buildkit");
        assert!(Reference::parse("Bad/Name").is_none());
    }
}
