//! Option values the C4 commands share, parsed as the Docker CLI's `opts`
//! package, `containerd/platforms`, `go-units` and pflag's slice flags
//! parse them, with their error text.

use std::io;
use std::io::BufRead;
use std::net::IpAddr;

use super::api;
use super::flags::Spec;
use super::Cli;
use super::CommandSpec;
use super::Failure;

/// A usage error (status 125) for `spec`'s command.
pub fn usage_error(cli: &Cli, spec: &CommandSpec, error: &str) -> Failure {
    Failure::usage(error, &format!("{} {}", cli.program, spec.usage), &format!("{} {}", cli.program, spec.path))
}

/// pflag's error for a value its `Set` refused.
pub fn invalid_flag(cli: &Cli, spec: &CommandSpec, flag: &Spec, value: &str, error: &str) -> Failure {
    usage_error(cli, spec, &format!("invalid argument \"{value}\" for \"{}\" flag: {error}", flag.display()))
}

/// The flag named `long` in `specs`.
pub fn flag<'a>(specs: &'a [Spec], long: &str) -> &'a Spec {
    specs.iter().find(|s| s.long == long).expect("flag is declared")
}

/// Docker's check of a flag's `version` annotation before the command
/// runs (`areFlagsSupported`): a flag that was set fails on an engine
/// below `version`.
pub fn require_version(cli: &mut Cli, set: bool, flag: &str, version: &str) -> Result<(), Failure> {
    if !set {
        return Ok(());
    }
    let api = cli.api()?;
    api.ping();
    if api::version_less(api.version(), version) {
        return Err(Failure::general(format!("\"--{flag}\" requires API version {version}, but the Docker daemon API version is {}", api.version())));
    }
    Ok(())
}

/// Docker's check of a command's `version` annotation.
pub fn require_command_version(cli: &mut Cli, path: &str, version: &str) -> Result<(), Failure> {
    let program = cli.program.clone();
    let api = cli.api()?;
    api.ping();
    if api::version_less(api.version(), version) {
        return Err(Failure::general(format!("{program} {path} requires API version {version}, but the Docker daemon API version is {}", api.version())));
    }
    Ok(())
}

/// pflag's `stringSlice`: each value is a CSV record.
pub fn string_slice(values: &[&str]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        out.extend(csv_record(value)?);
    }
    Ok(out)
}

/// One record of Go's `encoding/csv`, as pflag reads a slice flag.
fn csv_record(text: &str) -> Result<Vec<String>, String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut at_start = true;
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                    if !matches!(chars.peek(), None | Some(',')) {
                        return Err(format!("parse error on line 1, column {}: extraneous or missing \" in quoted-field", field.len() + 2));
                    }
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            ',' => {
                fields.push(std::mem::take(&mut field));
                at_start = true;
                continue;
            }
            '"' if at_start => quoted = true,
            '"' => return Err("parse error on line 1, column 1: bare \" in non-quoted-field".to_owned()),
            c => field.push(c),
        }
        at_start = false;
    }
    if quoted {
        return Err("parse error on line 1, column 1: extraneous or missing \" in quoted-field".to_owned());
    }
    fields.push(field);
    Ok(fields)
}

/// `opts.ValidateLabel`.
pub fn validate_label(value: &str) -> Result<(), String> {
    const WHITESPACE: &[char] = &[' ', '\t', '\n', '\u{b}', '\u{c}', '\r'];
    let key = value.split_once('=').map_or(value, |(k, _)| k).trim_start_matches(WHITESPACE);
    if key.is_empty() {
        return Err(format!("invalid label '{value}': empty name"));
    }
    if key.contains(WHITESPACE) {
        return Err(format!("label '{key}' contains whitespaces"));
    }
    Ok(())
}

/// `opts.ConvertKVStringsToMap` (and `MapOpts`): `key=value` pairs, a
/// later key replacing an earlier one, in the sorted order
/// `json.Marshal` writes a Go map.
pub fn kv_map(values: &[&str]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for value in values {
        let (k, v) = value.split_once('=').unwrap_or((value, ""));
        match out.iter_mut().find(|(key, _)| key == k) {
            Some(entry) => entry.1 = v.to_owned(),
            None => out.push((k.to_owned(), v.to_owned())),
        }
    }
    out.sort();
    out
}

/// A JSON object of strings, sorted as Go marshals a map.
pub fn json_map(pairs: &[(String, String)]) -> serde_json::Value {
    serde_json::Value::Object(pairs.iter().map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone()))).collect())
}

/// An OCI platform, as `containerd/platforms.Parse` produces it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: String,
    pub os_version: String,
    pub os_features: Vec<String>,
}

impl Platform {
    /// `platforms.Parse`. A single known OS takes this client's
    /// architecture, and a single known architecture this client's OS,
    /// as Go's `runtime.GOOS`/`GOARCH` give them.
    pub fn parse(specifier: &str) -> Result<Platform, String> {
        if specifier.contains('*') {
            return Err(format!("{}: wildcards not yet supported: invalid argument", go_quote(specifier)));
        }
        let parts: Vec<&str> = specifier.splitn(4, '/').collect();
        let mut p = Platform::default();
        for (i, part) in parts.iter().enumerate() {
            if i == 0 {
                let Some((os, version, features)) = os_component(part) else {
                    return Err(format!(
                        "{} is an invalid OS component of {}: OSAndVersion specifier component must match \"^([A-Za-z0-9_-]+)(?:\\\\(([A-Za-z0-9_.%-]*)((?:\\\\+[A-Za-z0-9_.%-]+)*)\\\\))?$\": invalid argument",
                        go_quote(part),
                        go_quote(specifier)
                    ));
                };
                p.os = normalize_os(&os);
                p.os_version = percent_decode(&version).ok_or_else(|| format!("{} has an invalid OS version {}: invalid URL escape", go_quote(specifier), go_quote(&version)))?;
                if !features.is_empty() {
                    p.os_features = features[1..].split('+').map(|f| percent_decode(f).unwrap_or_default()).collect();
                }
            } else if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
                return Err(format!("{} is an invalid component of {}: platform specifier component must match \"^[A-Za-z0-9_.-]+$\": invalid argument", go_quote(part), go_quote(specifier)));
            }
        }
        match parts.len() {
            1 => {
                if known_os(&p.os) {
                    p.architecture = host_arch().to_owned();
                    return Ok(p);
                }
                let (arch, variant) = normalize_arch(parts[0], "");
                p.architecture = arch;
                p.variant = if p.architecture == "arm" && variant == "v7" { String::new() } else { variant };
                if known_arch(&p.architecture) {
                    p.os = host_os().to_owned();
                    p.os_version = String::new();
                    p.os_features = Vec::new();
                    return Ok(p);
                }
                Err(format!("{}: unknown operating system or architecture: invalid argument", go_quote(specifier)))
            }
            2 => {
                let (arch, variant) = normalize_arch(parts[1], "");
                p.architecture = arch;
                p.variant = if p.architecture == "arm" && variant == "v7" { String::new() } else { variant };
                Ok(p)
            }
            3 => {
                let (arch, variant) = normalize_arch(parts[1], parts[2]);
                p.architecture = arch;
                p.variant = if p.architecture == "arm64" && variant.is_empty() { "v8".to_owned() } else { variant };
                Ok(p)
            }
            _ => Err(format!("{}: cannot parse platform specifier: invalid argument", go_quote(specifier))),
        }
    }

    /// `formatPlatform`: `os/arch[/variant]`, as a query value.
    pub fn path(&self) -> String {
        let mut out = self.os.clone();
        for part in [&self.architecture, &self.variant] {
            if !part.is_empty() {
                out.push('/');
                out.push_str(part);
            }
        }
        out
    }

    /// `json.Marshal` of an OCI `Platform`.
    pub fn json(&self) -> String {
        let mut out = String::from("{");
        super::value::json_string(&mut out, "architecture", true);
        out.push(':');
        super::value::json_string(&mut out, &self.architecture, true);
        out.push_str(",\"os\":");
        super::value::json_string(&mut out, &self.os, true);
        if !self.os_version.is_empty() {
            out.push_str(",\"os.version\":");
            super::value::json_string(&mut out, &self.os_version, true);
        }
        if !self.os_features.is_empty() {
            out.push_str(",\"os.features\":[");
            for (i, f) in self.os_features.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                super::value::json_string(&mut out, f, true);
            }
            out.push(']');
        }
        if !self.variant.is_empty() {
            out.push_str(",\"variant\":");
            super::value::json_string(&mut out, &self.variant, true);
        }
        out.push('}');
        out
    }
}

/// Go's `runtime.GOOS` for this client.
pub fn host_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

/// Go's `runtime.GOARCH` for this client.
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

fn os_component(part: &str) -> Option<(String, String, String)> {
    let name_end = part.find('(').unwrap_or(part.len());
    let name = &part[..name_end];
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return None;
    }
    if name_end == part.len() {
        return Some((name.to_owned(), String::new(), String::new()));
    }
    let inner = part[name_end + 1..].strip_suffix(')')?;
    let (version, features) = match inner.find('+') {
        Some(at) => (&inner[..at], &inner[at..]),
        None => (inner, ""),
    };
    let ok = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'%' | b'-'));
    if !ok(version) || !features.split('+').skip(1).all(|f| !f.is_empty() && ok(f)) {
        return None;
    }
    Some((name.to_owned(), version.to_owned(), features.to_owned()))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn normalize_os(os: &str) -> String {
    if os.is_empty() {
        return host_os().to_owned();
    }
    let os = os.to_lowercase();
    if os == "macos" { "darwin".to_owned() } else { os }
}

fn known_os(os: &str) -> bool {
    matches!(os, "aix" | "android" | "darwin" | "dragonfly" | "freebsd" | "hurd" | "illumos" | "ios" | "js" | "linux" | "nacl" | "netbsd" | "openbsd" | "plan9" | "solaris" | "windows" | "zos")
}

fn known_arch(arch: &str) -> bool {
    matches!(
        arch,
        "386" | "amd64" | "amd64p32" | "arm" | "armbe" | "arm64" | "arm64be" | "ppc64" | "ppc64le" | "loong64" | "mips" | "mipsle" | "mips64" | "mips64le" | "mips64p32" | "mips64p32le" | "ppc" | "riscv" | "riscv64" | "s390" | "s390x" | "sparc" | "sparc64" | "wasm"
    )
}

fn normalize_arch(arch: &str, variant: &str) -> (String, String) {
    let (arch, variant) = (arch.to_lowercase(), variant.to_lowercase());
    match arch.as_str() {
        "i386" => ("386".to_owned(), String::new()),
        "x86_64" | "x86-64" | "amd64" => ("amd64".to_owned(), if variant == "v1" { String::new() } else { variant }),
        "aarch64" | "arm64" => (
            "arm64".to_owned(),
            match variant.as_str() {
                "8" | "v8" | "v8.0" => String::new(),
                "9" | "9.0" | "v9.0" => "v9".to_owned(),
                _ => variant,
            },
        ),
        "armhf" => ("arm".to_owned(), "v7".to_owned()),
        "armel" => ("arm".to_owned(), "v6".to_owned()),
        "arm" => (
            "arm".to_owned(),
            match variant.as_str() {
                "" | "7" => "v7".to_owned(),
                "5" | "6" | "8" => format!("v{variant}"),
                _ => variant,
            },
        ),
        _ => (arch, variant),
    }
}

/// Go's `%q`.
pub fn go_quote(text: &str) -> String {
    super::template::go_quote(text)
}

/// `units.RAMInBytes`, with its error text.
pub fn ram_in_bytes(text: &str) -> Result<i64, String> {
    let Some(sep) = text.rfind(|c: char| c.is_ascii_digit() || c == '.' || c == ' ') else {
        return Err(format!("invalid size: '{text}'"));
    };
    let (num, suffix) = if text.as_bytes()[sep] == b' ' { (&text[..sep], &text[sep + 1..]) } else { (&text[..=sep], &text[sep + 1..]) };
    let size = parse_float(num)?;
    if size < 0.0 {
        return Err(format!("invalid size: '{text}'"));
    }
    if suffix.is_empty() {
        return Ok(size as i64);
    }
    let bad = |s: &str| Err(format!("invalid suffix: '{s}'"));
    if suffix.len() > 3 {
        return bad(&suffix.to_lowercase());
    }
    let sfx = suffix.to_lowercase();
    let first = sfx.as_bytes()[0];
    if first == b'b' {
        return if sfx.len() > 1 { bad(&sfx) } else { Ok(size as i64) };
    }
    let mul: f64 = match first {
        b'k' => 1024.0,
        b'm' => 1024.0 * 1024.0,
        b'g' => 1024.0 * 1024.0 * 1024.0,
        b't' => 1024f64.powi(4),
        b'p' => 1024f64.powi(5),
        _ => return bad(&sfx),
    };
    if (sfx.len() == 2 && &sfx[1..] != "b") || (sfx.len() == 3 && &sfx[1..] != "ib") {
        return bad(&sfx);
    }
    Ok((size * mul) as i64)
}

/// Go's `strconv.ParseFloat(s, 64)` for the decimal forms sizes use.
fn parse_float(text: &str) -> Result<f64, String> {
    let valid = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit() || b == b'.') && text.bytes().any(|b| b.is_ascii_digit()) && text.matches('.').count() <= 1;
    if !valid {
        return Err(format!("strconv.ParseFloat: parsing {}: invalid syntax", go_quote(text)));
    }
    text.parse::<f64>().map_err(|_| format!("strconv.ParseFloat: parsing {}: invalid syntax", go_quote(text)))
}

/// `opts.ParseCPUs`: a rational number of CPUs, in units of 1e-9.
pub fn parse_cpus(text: &str) -> Result<i64, String> {
    let fail = || format!("failed to parse {text} as a rational number");
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (int_part, frac_part) = body.split_once('.').unwrap_or((body, ""));
    if (int_part.is_empty() && frac_part.is_empty()) || !int_part.bytes().all(|b| b.is_ascii_digit()) || !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(fail());
    }
    let frac = frac_part.trim_end_matches('0');
    if frac.len() > 9 {
        return Err("value is too precise".to_owned());
    }
    let whole: i128 = if int_part.is_empty() { 0 } else { int_part.parse().map_err(|_| fail())? };
    let mut nanos: i128 = whole * 1_000_000_000;
    if !frac.is_empty() {
        let scaled: i128 = frac.parse::<i128>().map_err(|_| fail())? * 10i128.pow(9 - frac.len() as u32);
        nanos += scaled;
    }
    let nanos = if negative { -nanos } else { nanos };
    Ok(nanos as i64)
}

/// `opts.ParseRestartPolicy`: `(name, maximum retry count)`.
pub fn restart_policy(policy: &str) -> Result<(String, i64), String> {
    let (name, count) = policy.split_once(':').unwrap_or((policy, ""));
    if policy.contains(':') && name.is_empty() {
        return Err("invalid restart policy format: no policy provided before colon".to_owned());
    }
    let count = if count.is_empty() { 0 } else { count.parse::<i64>().map_err(|_| "invalid restart policy format: maximum retry count must be an integer".to_owned())? };
    Ok((name.to_owned(), count))
}

/// pflag's `ip` flag value.
pub fn parse_ip(text: &str) -> Result<IpAddr, String> {
    text.trim().parse::<IpAddr>().map_err(|_| format!("failed to parse IP: {}", go_quote(text)))
}

/// A CIDR prefix as Go's `net.ParseCIDR` reads it: the address and the
/// prefix length.
pub fn parse_cidr(text: &str) -> Option<(IpAddr, u8)> {
    let (addr, bits) = text.split_once('/')?;
    let addr: IpAddr = addr.parse().ok()?;
    if bits.is_empty() || bits.len() > 3 || !bits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bits: u8 = bits.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    (bits <= max).then_some((addr, bits))
}

/// Whether `prefix` contains `ip` (`net.IPNet.Contains`).
pub fn cidr_contains(prefix: (IpAddr, u8), ip: IpAddr) -> bool {
    match (prefix.0, ip) {
        (IpAddr::V4(net), IpAddr::V4(ip)) => {
            let mask = if prefix.1 == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.1)) };
            u32::from(net) & mask == u32::from(ip) & mask
        }
        (IpAddr::V6(net), IpAddr::V6(ip)) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return cidr_contains(prefix, IpAddr::V4(v4));
            }
            let mask = if prefix.1 == 0 { 0 } else { u128::MAX << (128 - u32::from(prefix.1)) };
            u128::from(net) & mask == u128::from(ip) & mask
        }
        (IpAddr::V4(_), IpAddr::V6(ip)) => ip.to_ipv4_mapped().is_some_and(|v4| cidr_contains(prefix, IpAddr::V4(v4))),
        (IpAddr::V6(_), IpAddr::V4(_)) => false,
    }
}

/// The masked network of a prefix, as `net.IPNet.String` prints it.
pub fn cidr_network(prefix: (IpAddr, u8)) -> String {
    match prefix.0 {
        IpAddr::V4(a) => {
            let mask = if prefix.1 == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.1)) };
            format!("{}/{}", std::net::Ipv4Addr::from(u32::from(a) & mask), prefix.1)
        }
        IpAddr::V6(a) => {
            let mask = if prefix.1 == 0 { 0 } else { u128::MAX << (128 - u32::from(prefix.1)) };
            format!("{}/{}", std::net::Ipv6Addr::from(u128::from(a) & mask), prefix.1)
        }
    }
}

/// Whether a file descriptor is a terminal.
pub fn is_terminal(fd: i32) -> bool {
    // SAFETY: isatty only inspects the descriptor and touches no memory.
    unsafe { libc::isatty(fd) == 1 }
}

/// `prompt.Confirm`: writes `message [y/N] ` to stdout and reads one line
/// of stdin; only `y` or `Y` (around spaces) confirms. End of input
/// declines.
pub fn confirm(cli: &mut Cli, message: &str) -> Result<bool, Failure> {
    let message = if message.is_empty() { "Are you sure you want to proceed?" } else { message };
    cli.out(&format!("{message} [y/N] "))?;
    let mut line = String::new();
    let stdin = io::stdin();
    let mut lock = stdin.lock();
    let _ = lock.read_line(&mut line);
    Ok(line.trim().eq_ignore_ascii_case("y"))
}

/// Docker's `tui` note or warning on a stream that is not a terminal:
/// a blank line, the header, and the text with its lines indented under
/// the first.
pub fn plain_note(header: &str, text: &str) -> String {
    let mut out = format!("\n{header}");
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push_str(&" ".repeat(header.chars().count()));
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `tui.PrintNote`'s plain header.
pub const NOTE: &str = " Info -> ";
/// `tui.PrintWarning`'s plain header.
pub const WARNING: &str = " Warn -> ";

/// Writes to a stream that may be discarded (`--quiet`).
pub enum Out {
    Stdout,
    Discard,
}

impl Out {
    pub fn write(&self, cli: &mut Cli, text: &str) -> Result<(), Failure> {
        match self {
            Out::Stdout => cli.out(text),
            Out::Discard => Ok(()),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Out::Stdout) && is_terminal(1)
    }
}

/// `sortorder.NaturalCompare`: runs of digits compare as numbers.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    if natural_less(a, b) {
        std::cmp::Ordering::Less
    } else if natural_less(b, a) {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    }
}

fn natural_less(a: &str, b: &str) -> bool {
    let (s1, s2) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < s1.len() && j < s2.len() {
        let (c1, c2) = (s1[i], s2[j]);
        let (d1, d2) = (c1.is_ascii_digit(), c2.is_ascii_digit());
        if d1 != d2 {
            return d1;
        }
        if !d1 {
            if c1 != c2 {
                return c1 < c2;
            }
            i += 1;
            j += 1;
            continue;
        }
        while i < s1.len() && s1[i] == b'0' {
            i += 1;
        }
        while j < s2.len() && s2[j] == b'0' {
            j += 1;
        }
        let (n1, n2) = (i, j);
        while i < s1.len() && s1[i].is_ascii_digit() {
            i += 1;
        }
        while j < s2.len() && s2[j].is_ascii_digit() {
            j += 1;
        }
        if i - n1 != j - n2 {
            return i - n1 < j - n2;
        }
        if s1[n1..i] != s2[n2..j] {
            return s1[n1..i] < s2[n2..j];
        }
        if n1 != n2 {
            return n1 < n2;
        }
    }
    s1.len() < s2.len()
}

/// The `Label` method of a formatter context: one label's value, or
/// empty.
pub fn label_method(labels: Vec<(String, String)>) -> super::value::Method {
    std::rc::Rc::new(move |args: &[super::value::Value]| {
        let [name] = args else { return Err(format!("wrong number of args for Label: want 1 got {}", args.len())) };
        let super::value::Value::Str(name) = name else { return Err(format!("wrong type for value; expected string; got {}", name.type_name())) };
        Ok(super::value::Value::str(labels.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).unwrap_or("")))
    })
}

/// A map of strings from engine JSON, in key order.
pub fn string_map(v: Option<&super::value::Value>) -> Vec<(String, String)> {
    match v {
        Some(super::value::Value::Map(entries)) => entries.iter().map(|(k, v)| (k.clone(), v.text().to_owned())).collect(),
        _ => Vec::new(),
    }
}

/// `key=value` pairs sorted and joined by commas, as the formatters'
/// `Labels` print them.
pub fn joined_labels(labels: &[(String, String)]) -> String {
    let mut joined: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    joined.sort();
    joined.join(",")
}

/// Go's `time.Time.String` of an RFC 3339 time as the engine wrote it,
/// in the zone it names: `2006-01-02 15:04:05.999999999 -0700 MST`.
pub fn go_time_string(rfc3339: &str) -> String {
    let (date, rest) = rfc3339.split_once('T').unwrap_or((rfc3339, "00:00:00Z"));
    let zone_at = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(zone_at);
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let frac = frac.trim_end_matches('0');
    let frac = if frac.is_empty() { String::new() } else { format!(".{frac}") };
    let (offset, name) = match zone {
        "" | "Z" | "z" => ("+0000".to_owned(), "UTC".to_owned()),
        z => {
            let compact = z.replace(':', "");
            (compact.clone(), compact)
        }
    };
    format!("{date} {hms}{frac} {offset} {name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_normalize_as_containerd_does() {
        let p = Platform::parse("linux/arm64").unwrap();
        assert_eq!((p.path(), p.json()), ("linux/arm64".to_owned(), r#"{"architecture":"arm64","os":"linux"}"#.to_owned()));
        assert_eq!(Platform::parse("Linux/aarch64/v8").unwrap().path(), "linux/arm64/v8");
        assert_eq!(Platform::parse("linux/arm").unwrap().path(), "linux/arm");
        assert_eq!(Platform::parse("linux/x86_64").unwrap().path(), "linux/amd64");
        assert_eq!(Platform::parse("amd64").unwrap().path(), format!("{}/amd64", host_os()));
        assert_eq!(Platform::parse("bogus").unwrap_err(), "\"bogus\": unknown operating system or architecture: invalid argument");
        assert!(Platform::parse("linux/a b").unwrap_err().starts_with("\"a b\" is an invalid component of \"linux/a b\""));
    }

    #[test]
    fn sizes_cpus_and_slices_parse_as_docker_does() {
        assert_eq!(ram_in_bytes("64m"), Ok(64 << 20));
        assert_eq!(ram_in_bytes("1.5g"), Ok(1610612736));
        assert_eq!(ram_in_bytes("10"), Ok(10));
        assert_eq!(ram_in_bytes("10 KiB"), Ok(10240));
        assert_eq!(ram_in_bytes("abc"), Err("invalid size: 'abc'".to_owned()));
        assert_eq!(ram_in_bytes("10x"), Err("invalid suffix: 'x'".to_owned()));
        assert_eq!(parse_cpus("1.5"), Ok(1_500_000_000));
        assert_eq!(parse_cpus("0.0000000001"), Err("value is too precise".to_owned()));
        assert_eq!(parse_cpus("x"), Err("failed to parse x as a rational number".to_owned()));
        assert_eq!(string_slice(&["a,b", "\"c,d\",e"]).unwrap(), vec!["a", "b", "c,d", "e"]);
        assert_eq!(restart_policy("on-failure:3"), Ok(("on-failure".to_owned(), 3)));
        assert!(restart_policy(":3").is_err());
    }

    #[test]
    fn natural_order_and_times_match_go() {
        let mut names = vec!["net10", "net2", "bridge", "net02", "host"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["bridge", "host", "net2", "net02", "net10"]);
        assert_eq!(go_time_string("2026-11-29T04:41:57.120000000Z"), "2026-11-29 04:41:57.12 +0000 UTC");
        assert_eq!(go_time_string("2026-11-29T04:41:57+01:00"), "2026-11-29 04:41:57 +0100 +0100");
    }

    #[test]
    fn cidrs_contain_as_go_does() {
        let net = parse_cidr("10.1.0.0/16").unwrap();
        assert!(cidr_contains(net, "10.1.2.3".parse().unwrap()));
        assert!(!cidr_contains(net, "10.2.0.1".parse().unwrap()));
        assert_eq!(cidr_network(parse_cidr("10.1.2.3/16").unwrap()), "10.1.0.0/16");
        assert!(parse_cidr("10.1.0.0").is_none());
    }
}
