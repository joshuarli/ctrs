//! `create` and `run`: Docker's `cli/command/container/{create,run}.go`, the
//! image pull they make for a missing image (moby `ImagePull` and the
//! `jsonmessage` display), and the attach, wait and start sequence of
//! `runContainer`.

use std::io::Write as _;
use std::sync::mpsc;

use serde_json::json;
use serde_json::Value;

use super::super::api::ApiError;
use super::super::api::Query;
use super::super::flags::Parsed;
use super::super::flags::Spec;
use super::super::format;
use super::super::format::Reference;
use super::super::streams;
use super::super::streams::Attached;
use super::super::streams::Ended;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::transport::RequestBody;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::copts;
use super::help;
use super::lifecycle;
use super::lifecycle::ExitWait;
use super::specs;
use super::units;
use super::CidFile;
use super::Needs;

/// `run`'s own flags, then those it shares with `create`.
const RUN_ONLY: &[Spec] = &[Spec::bool("detach", Some('d')), Spec::value("detach-keys", None, "string"), Spec::bool("sig-proxy", None)];

static RUN_FLAGS: std::sync::LazyLock<Vec<Spec>> = std::sync::LazyLock::new(|| RUN_ONLY.iter().chain(copts::COMMON).copied().collect());

fn run_flags() -> &'static [Spec] {
    &RUN_FLAGS
}

const CREATE_FLAGS: &[Spec] = copts::COMMON;

specs!(CREATE, CONTAINER_CREATE, "container", "create", "[OPTIONS] IMAGE [COMMAND] [ARG...]", help::CREATE, CREATE_FLAGS, Arity::AtLeast(1), false, Some(("1.56", help::CREATE_BEFORE_1_56)));

const NEEDS: &[(&str, Needs)] = &[
    ("platform", Needs::Version("1.32")),
    ("stop-timeout", Needs::Version("1.25")),
    ("cgroupns", Needs::Version("1.41")),
    ("gpus", Needs::Version("1.40")),
    ("health-start-period", Needs::Version("1.29")),
    ("health-start-interval", Needs::Version("1.44")),
    ("cpu-rt-period", Needs::Version("1.25")),
    ("cpu-rt-runtime", Needs::Version("1.25")),
    ("cpus", Needs::Version("1.25")),
    ("init", Needs::Version("1.25")),
    ("annotation", Needs::Version("1.43")),
    ("umask", Needs::Version("1.56")),
    ("umask", Needs::OsType("linux")),
    ("cpu-count", Needs::OsType("windows")),
    ("cpu-percent", Needs::OsType("windows")),
    ("io-maxbandwidth", Needs::OsType("windows")),
    ("io-maxiops", Needs::OsType("windows")),
];

pub fn create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_create(cli, &CREATE, args)
}

pub fn container_create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_create(cli, &CONTAINER_CREATE, args)
}

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = super::super::CommandSpec { path: "run", usage: "run [OPTIONS] IMAGE [COMMAND] [ARG...]", help: help::RUN, flags: run_flags(), arity: Arity::AtLeast(1), interspersed: false, older_help: Some(("1.56", help::RUN_BEFORE_1_56)) };
    run_run(cli, &spec, args)
}

pub fn container_run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let spec = super::super::CommandSpec {
        path: "container run",
        usage: "container run [OPTIONS] IMAGE [COMMAND] [ARG...]",
        help: help::RUN,
        flags: run_flags(),
        arity: Arity::AtLeast(1),
        interspersed: false,
        older_help: Some(("1.56", help::RUN_BEFORE_1_56)),
    };
    run_run(cli, &spec, args)
}

/// When `create` and `run` pull: `--pull`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pull {
    Always,
    Missing,
    Never,
}

fn pull_option(cli: &Cli, command: &str, value: &str) -> Result<Pull, Failure> {
    match value {
        "always" => Ok(Pull::Always),
        "missing" | "" => Ok(Pull::Missing),
        "never" => Ok(Pull::Never),
        other => Err(Failure::new(125, super::with_help(cli, command, &format!("invalid pull option: '{other}': must be one of \"always\", \"missing\" or \"never\"")))),
    }
}

/// The parts of `config.json` these commands read that the client's
/// configuration does not keep: `detachKeys` and `proxies`.
fn client_config(cli: &Cli) -> Value {
    std::fs::read(cli.config_dir.join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

/// `ParseProxyConfig`: the configured proxies, for the engine's host or
/// `default`, as environment variables the `-e` values do not set.
fn proxy_env(cli: &mut Cli, env: Vec<String>) -> Result<Vec<String>, Failure> {
    let config = client_config(cli);
    let host = cli.endpoint()?.host.clone();
    let proxies = config.get("proxies").cloned().unwrap_or(Value::Null);
    let chosen = proxies.get(&host).or_else(|| proxies.get("default")).cloned().unwrap_or(Value::Null);
    let mut keys: Vec<(String, Option<String>)> = Vec::new();
    for e in env {
        let (k, v) = match e.split_once('=') {
            Some((k, v)) => (k.to_owned(), Some(v.to_owned())),
            None => (e.clone(), None),
        };
        match keys.iter_mut().find(|(key, _)| *key == k) {
            Some(slot) => slot.1 = v,
            None => keys.push((k, v)),
        }
    }
    for (var, field) in [("HTTP_PROXY", "httpProxy"), ("HTTPS_PROXY", "httpsProxy"), ("NO_PROXY", "noProxy"), ("FTP_PROXY", "ftpProxy"), ("ALL_PROXY", "allProxy")] {
        let Some(value) = chosen.get(field).and_then(Value::as_str).filter(|v| !v.is_empty()) else { continue };
        for name in [var.to_owned(), var.to_ascii_lowercase()] {
            if !keys.iter().any(|(k, _)| *k == name) {
                keys.push((name, Some(value.to_owned())));
            }
        }
    }
    Ok(keys.into_iter().map(|(k, v)| v.map_or(k.clone(), |v| format!("{k}={v}"))).collect())
}

/// What `runCreate` and `runRun` share: the checks, the engine's OS and the
/// parsed container.
fn prepare(cli: &mut Cli, parsed: &mut Parsed, command: &str) -> Result<(copts::Container, Pull), Failure> {
    let pull = pull_option(cli, command, parsed.last("pull").unwrap_or("missing"))?;
    for flag in copts::REFUSED {
        if parsed.is_set(flag) {
            return Err(Failure::new(125, format!("{}: {} --{flag} is not implemented yet; it does not fall back to Docker", cli.program, command)));
        }
    }
    let lifecycle_note = |cli: &mut Cli, flag: &str, note: &str| lifecycle::deprecated(cli, parsed, flag, note);
    lifecycle_note(cli, "kernel-memory", "and no longer supported by the kernel")?;
    lifecycle_note(cli, "disable-content-trust", "support for docker content trust was removed")?;
    super::check_supported(cli, parsed, NEEDS)?;
    let env: Vec<String> = parsed.all("env").iter().map(|e| (*e).to_owned()).collect();
    let env = proxy_env(cli, env)?;
    parsed.flags.retain(|(name, _)| *name != "env");
    let expanded: Vec<(&'static str, String)> = env.into_iter().map(|e| ("env", e)).collect();
    parsed.flags.extend(expanded);
    let ping = cli.api()?.ping().cloned();
    if ping.is_none() {
        cli.api()?.request("GET", "/_ping", &Query::new(), RequestBody::Empty)?;
    }
    let os_type = ping.and_then(|p| p.os_type).unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_default();
    let container = copts::parse(parsed, &cli.env, &os_type, &cwd).map_err(|e| Failure::new(125, super::with_help(cli, command, &e)))?;
    Ok((container, pull))
}

fn run_create(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(mut parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let (container, pull) = prepare(cli, &mut parsed, "create")?;
    let id = create_container(cli, &parsed, &container, pull)?;
    cli.out(&format!("{id}\n"))
}

/// `createContainer`: creates, pulling first for `--pull always`, or after
/// a missing image for `--pull missing`; prints the engine's warnings and
/// writes `--cidfile`.
fn create_container(cli: &mut Cli, parsed: &Parsed, container: &copts::Container, pull: Pull) -> Result<String, Failure> {
    let platform = parsed.last("platform").unwrap_or("").to_owned();
    if !platform.is_empty() {
        normalize_platform(&platform).map_err(Failure::general)?;
    }
    let mut cid = CidFile::create(parsed.last("cidfile").unwrap_or("")).map_err(Failure::general)?;
    let image = parsed.args[0].clone();
    let named = check_reference(&image).map_err(Failure::general)?.then(|| Reference::parse(&image)).flatten();
    let quiet = parsed.bool("quiet");
    if pull == Pull::Always {
        pull_image(cli, &image, &platform, quiet)?;
    }
    let mut body = json!(container.config);
    let mut host = container.host_config.clone();
    let (rows, cols) = streams::STDOUT.size();
    host.insert("ConsoleSize".to_owned(), json!([rows, cols]));
    body["HostConfig"] = Value::Object(host);
    body["NetworkingConfig"] = container.networking.clone();
    let bytes = super::json_body(&body);
    let mut query = Query::new();
    if let Some(name) = parsed.last("name").filter(|n| !n.is_empty()) {
        query.push("name", name);
    }
    if !platform.is_empty() {
        query.push("platform", normalize_platform(&platform).map_err(Failure::general)?);
    }
    let send = |cli: &mut Cli| cli.api().map_err(|f| (false, f))?.request("POST", "/containers/create", &query, RequestBody::Bytes { content_type: "application/json", data: &bytes }).map_err(|e| (e.is_not_found(), Failure::from(e)));
    let mut response = match send(cli) {
        Ok(r) => r,
        Err((true, _)) if pull == Pull::Missing && named.is_some() => {
            if !quiet {
                let mut tagged = Reference::parse(&image).expect("parsed above");
                if tagged.tag.is_none() && tagged.digest.is_none() {
                    tagged.tag = Some("latest".to_owned());
                }
                cli.err(&format!("Unable to find image '{}' locally\n", tagged.familiar_string()))?;
            }
            pull_image(cli, &image, &platform, quiet)?;
            send(cli).map_err(|(_, f)| f)?
        }
        Err((_, f)) => return Err(f),
    };
    let created: Value = serde_json::from_slice(&response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?).map_err(|e| Failure::general(e.to_string()))?;
    for warning in created.get("Warnings").and_then(Value::as_array).into_iter().flatten() {
        cli.err(&format!("WARNING: {}\n", warning.as_str().unwrap_or("")))?;
    }
    let id = created.get("Id").and_then(Value::as_str).unwrap_or("").to_owned();
    cid.write(&id).map_err(Failure::general)?;
    Ok(id)
}

/// distribution's `ParseAnyReference`: an image ID or digest (no pull), or
/// a name with an optional tag and digest, in the reference grammar;
/// `true` for a name.
fn check_reference(image: &str) -> Result<bool, String> {
    let hex = |s: &str, min: usize| s.len() >= min && s.bytes().all(|b| b.is_ascii_hexdigit());
    if image.len() == 64 && hex(image, 64) {
        return Ok(false);
    }
    if let Some((algorithm, encoded)) = image.split_once(':')
        && algorithm.bytes().all(|b| b.is_ascii_alphanumeric())
        && !algorithm.is_empty()
        && hex(encoded, 32)
        && !image.contains('/')
    {
        return Ok(false);
    }
    let invalid = || "invalid reference format".to_owned();
    let (rest, digest) = match image.split_once('@') {
        Some((r, d)) => (r, Some(d)),
        None => (image, None),
    };
    if let Some(d) = digest {
        let (algorithm, encoded) = d.split_once(':').ok_or_else(invalid)?;
        if algorithm.is_empty() || !algorithm.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) || !hex(encoded, 32) {
            return Err(invalid());
        }
    }
    let slash = rest.rfind('/').map_or(0, |i| i + 1);
    let (name, tag) = match rest[slash..].rfind(':') {
        Some(i) => (&rest[..slash + i], Some(&rest[slash + i + 1..])),
        None => (rest, None),
    };
    if let Some(tag) = tag {
        let mut chars = tag.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if !first_ok || tag.len() > 128 || !tag.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
            return Err(invalid());
        }
    }
    if name.is_empty() || name.len() > 255 {
        return Err(invalid());
    }
    let mut components: Vec<&str> = name.split('/').collect();
    let first = components[0];
    let has_domain = components.len() > 1 && (first.contains(['.', ':']) || first == "localhost" || first.bytes().any(|b| b.is_ascii_uppercase()));
    if has_domain {
        let host = first.split_once(':').map_or(first, |(h, port)| {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return "";
            }
            h
        });
        let label_ok = |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && !l.starts_with('-') && !l.ends_with('-');
        let ipv6 = host.starts_with('[') && host.ends_with(']');
        if !(ipv6 || host.split('.').all(label_ok)) {
            return Err(invalid());
        }
        components.remove(0);
    }
    for component in &components {
        if component.bytes().any(|b| b.is_ascii_uppercase()) {
            let path = if has_domain { name.split_once('/').map_or(name, |(_, p)| p).to_owned() } else if name.contains('/') { name.to_owned() } else { format!("library/{name}") };
            return Err(format!("invalid reference format: repository name ({path}) must be lowercase"));
        }
        if !path_component(component) {
            return Err(invalid());
        }
    }
    Ok(true)
}

/// `[a-z0-9]+` joined by `.`, `_`, `__` or runs of `-`.
fn path_component(c: &str) -> bool {
    let bytes = c.as_bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if bytes.is_empty() || !alnum(bytes[0]) || !alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if alnum(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !alnum(bytes[i]) {
            i += 1;
        }
        let sep = &c[start..i];
        if !(sep == "." || sep == "_" || sep == "__" || sep.bytes().all(|b| b == b'-')) {
            return false;
        }
    }
    true
}

/// `platforms.Parse` and `FormatAll`: `os[/arch[/variant]]`, normalized.
fn normalize_platform(platform: &str) -> Result<String, String> {
    let parts: Vec<&str> = platform.split('/').collect();
    let lower = |s: &str| s.to_ascii_lowercase();
    let bad = || format!("\"{platform}\": unknown operating system or architecture: invalid argument");
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(format!("\"{platform}\": invalid platform specifier"));
    }
    let os = lower(parts[0]);
    let known_os = ["linux", "windows", "darwin", "freebsd", "netbsd", "openbsd", "solaris", "illumos", "aix", "android", "dragonfly", "ios", "js", "plan9", "wasip1", "zos"];
    if !known_os.contains(&os.as_str()) {
        return Err(bad());
    }
    let mut arch = parts.get(1).map(|a| lower(a)).unwrap_or_else(|| if cfg!(target_arch = "aarch64") { "arm64".to_owned() } else { "amd64".to_owned() });
    let mut variant = parts.get(2).map(|v| lower(v));
    match arch.as_str() {
        "aarch64" => arch = "arm64".to_owned(),
        "x86_64" | "x86-64" => arch = "amd64".to_owned(),
        "armhf" => {
            arch = "arm".to_owned();
            variant = Some("v7".to_owned());
        }
        "armel" => {
            arch = "arm".to_owned();
            variant = Some("v6".to_owned());
        }
        _ => {}
    }
    if arch == "arm64" && variant.as_deref() == Some("v8") {
        variant = None;
    }
    Ok(match variant {
        Some(v) => format!("{os}/{arch}/{v}"),
        None => format!("{os}/{arch}"),
    })
}

/// `pullImage`: `POST /images/create` and its progress on stderr, or on
/// nothing with `--quiet`.
fn pull_image(cli: &mut Cli, image: &str, platform: &str, quiet: bool) -> Result<(), Failure> {
    let named = Reference::parse(image).ok_or_else(|| Failure::general("invalid reference format"))?;
    let mut query = Query::new();
    query.push("fromImage", named.familiar_name());
    query.push("tag", named.digest.clone().or_else(|| named.tag.clone()).unwrap_or_else(|| "latest".to_owned()));
    if !platform.is_empty() {
        query.push("platform", normalize_platform(platform).map_err(Failure::general)?);
    }
    let auth = registry_auth(cli, &named);
    let headers: Vec<(String, String)> = auth.into_iter().map(|a| ("X-Registry-Auth".to_owned(), a)).collect();
    let response = cli.api()?.request_with("POST", "/images/create", &query, &headers, RequestBody::Empty)?;
    let out = if quiet { None } else { Some(streams::STDERR) };
    display_messages(response.body, out)
}

/// The credentials `config.json` stores inline for the image's registry,
/// as `X-Registry-Auth` carries them; none means an anonymous pull.
fn registry_auth(cli: &Cli, named: &Reference) -> Option<String> {
    let config = client_config(cli);
    let key = if named.domain == "docker.io" { "https://index.docker.io/v1/".to_owned() } else { named.domain.clone() };
    let entry = config.get("auths")?.get(&key)?;
    let auth = entry.get("auth").and_then(Value::as_str)?;
    let decoded = base64_decode(auth)?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    let json = serde_json::to_vec(&json!({"username": user, "password": pass, "serveraddress": key})).ok()?;
    Some(base64_url(&json))
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn base64_url(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// moby's `DisplayJSONMessagesStream`: each message on its own line, or on
/// a terminal, each layer's progress on its own line, updated in place.
pub fn display_messages(body: impl std::io::Read, out: Option<streams::Fd>) -> Result<(), Failure> {
    let terminal = out.is_some_and(streams::Fd::is_terminal);
    let width = match out {
        Some(fd) if terminal => match fd.size() {
            (0, 0) => 200,
            (_, cols) => cols,
        },
        _ => 200,
    };
    let mut ids: Vec<String> = Vec::new();
    let mut reader = std::io::BufReader::new(body);
    let mut sink = out;
    let mut emit = |text: &str| -> Result<(), Failure> {
        if let Some(fd) = sink.as_mut() {
            fd.write_all(text.as_bytes()).map_err(|e| Failure::from(streams::CopyError::Write(e)))?;
        }
        Ok(())
    };
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let n = std::io::BufRead::read_until(&mut reader, b'\n', &mut buffer).map_err(|e| Failure::general(super::super::errno_text(&e)))?;
        if n == 0 {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let jm: Value = serde_json::from_str(line).map_err(|e| Failure::general(e.to_string()))?;
        if jm.get("aux").is_some_and(|a| !a.is_null()) {
            continue;
        }
        let id = jm.get("id").and_then(Value::as_str).unwrap_or("");
        let progress = jm.get("progressDetail").filter(|p| p.is_object());
        let mut diff = 0;
        if !id.is_empty() && progress.is_some() {
            let line_no = match ids.iter().position(|i| i == id) {
                Some(n) => n,
                None => {
                    ids.push(id.to_owned());
                    if terminal {
                        emit("\n")?;
                    }
                    ids.len() - 1
                }
            };
            diff = ids.len() - line_no;
            if terminal && diff > 0 {
                emit(&format!("\x1b[{diff}A"))?;
            }
        } else {
            ids.clear();
        }
        if let Some(error) = jm.get("errorDetail").filter(|e| e.is_object()) {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("").to_owned();
            return Err(Failure::general(message));
        }
        let status = jm.get("status").and_then(Value::as_str).unwrap_or("");
        let stream = jm.get("stream").and_then(Value::as_str).unwrap_or("");
        let num = |key: &str| progress.and_then(|p| p.get(key)).and_then(Value::as_i64).unwrap_or(0);
        let (current, total) = (num("current"), num("total"));
        let mut text = String::new();
        let mut endl = "";
        if terminal && stream.is_empty() && progress.is_some() {
            text.push_str("\x1b[2K\r");
            endl = "\r";
        } else if progress.is_some() && (current > 0 || total > 0) {
            if !id.is_empty() && terminal && diff > 0 {
                emit(&format!("\x1b[{diff}B"))?;
            }
            continue;
        }
        if !id.is_empty() {
            text.push_str(&format!("{id}: "));
        }
        if let Some(p) = progress.filter(|_| terminal) {
            text.push_str(&format!("{status} {}{endl}", tui_progress(p, width)));
        } else if !stream.is_empty() {
            text.push_str(&format!("{stream}{endl}"));
        } else {
            text.push_str(&format!("{status}{endl}\n"));
        }
        emit(&text)?;
        if !id.is_empty() && terminal && diff > 0 {
            emit(&format!("\x1b[{diff}B"))?;
        }
    }
}

/// `RenderTUIProgress`.
fn tui_progress(p: &Value, width: u16) -> String {
    let num = |key: &str| p.get(key).and_then(Value::as_i64).unwrap_or(0);
    let (current, total, start) = (num("current"), num("total"), num("start"));
    let unit = p.get("units").and_then(Value::as_str).unwrap_or("");
    let hide = p.get("hidecounts").and_then(Value::as_bool).unwrap_or(false);
    if current <= 0 && total <= 0 {
        return String::new();
    }
    if total <= 0 {
        return if unit.is_empty() { format!("{:>8}", format::human_size_precision(current as f64, 4)) } else { format!("{current} {unit}") };
    }
    let percentage = (((current as f64 / total as f64) * 100.0) as i64 / 2).min(50);
    let mut bar = String::new();
    if width > 110 {
        let spaces = (50 - percentage).max(0) as usize;
        bar = format!("[{}>{}] ", "=".repeat(percentage.max(0) as usize), " ".repeat(spaces));
    }
    let numbers = if hide {
        String::new()
    } else if unit.is_empty() {
        let c = format::human_size_precision(current as f64, 4);
        if current > total { format!("{c:>8}") } else { format!("{c:>8}/{}", format::human_size_precision(total as f64, 4)) }
    } else if current > total {
        format!("{current} {unit}")
    } else {
        format!("{current}/{total} {unit}")
    };
    let mut left = String::new();
    if width > 50 && current > 0 && start > 0 && percentage < 50 {
        let now = units::now_nanos();
        let from_start = now - i128::from(start) * 1_000_000_000;
        let per = from_start / i128::from(current);
        let remaining = i128::from(total - current) * per;
        let rounded = ((remaining + 500_000_000).div_euclid(1_000_000_000)) * 1_000_000_000;
        left = format!(" {}", units::duration_string(rounded as i64));
    }
    format!("{bar}{numbers}{left}")
}

fn run_run(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(mut parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let mut signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let (mut container, pull) = prepare(cli, &mut parsed, "run")?;
    let detach = parsed.bool("detach");
    let sig_proxy = parsed.last("sig-proxy").is_none_or(|v| v == "true");
    if !detach {
        super::attach::check_tty(container.attach_stdin, container.tty)?;
    } else {
        if container.attach_given {
            return Err(Failure::general("conflicting options: cannot specify both --attach and --detach"));
        }
        container.attach_stdin = false;
        container.attach_stdout = false;
        container.attach_stderr = false;
        for key in ["AttachStdin", "AttachStdout", "AttachStderr", "StdinOnce"] {
            container.config.insert(key.to_owned(), json!(false));
        }
    }
    let flag_keys = parsed.last("detach-keys").unwrap_or("").to_owned();
    let detach_keys = if flag_keys.is_empty() { client_config(cli).get("detachKeys").and_then(Value::as_str).unwrap_or("").to_owned() } else { flag_keys.clone() };
    streams::validate_detach_keys(&flag_keys)?;
    let id = create_container(cli, &parsed, &container, pull).map_err(|f| if f.message.is_empty() { f } else { super::status_error(cli, "run", &f.message) })?;
    signals.set_on_terminate(OnTerminate::Note);
    if sig_proxy {
        let api = cli.api()?.clone();
        signals.forward_to(&api, &id)?;
    }
    let attach = container.attach_stdin || container.attach_stdout || container.attach_stderr;
    let tty = container.tty;
    if !attach {
        cli.out(&format!("{id}\n"))?;
        let status = ExitWait::send(cli.api()?, &id, container.auto_remove);
        if let Err(e) = start(cli, &id) {
            if container.auto_remove {
                status.status();
            }
            return Err(super::status_error(cli, "run", e.message()));
        }
        return Ok(());
    }
    let attached = Attached {
        stdin: container.attach_stdin,
        stdout: container.attach_stdout,
        stderr: container.attach_stderr.then_some(if tty { streams::STDOUT } else { streams::STDERR }),
        tty,
        detach_keys,
    };
    let conn = lifecycle::attach_request(cli.api()?, &id, &attached, false)?;
    let stream_socket = conn.socket().try_clone().map_err(|e| Failure::general(super::super::errno_text(&e)))?;
    let env = cli.env.clone();
    let status = ExitWait::send(cli.api()?, &id, container.auto_remove);
    let wait_socket = status.canceller();
    let stop = |socket: &Option<std::os::unix::net::UnixStream>| {
        if let Some(s) = socket {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    };
    enum Done {
        Stream(Result<Ended, Failure>),
        Status(Result<i64, String>),
    }
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(2);
        let stream_tx = tx.clone();
        let attached = &attached;
        let env = &env;
        let streamer = scope.spawn(move || {
            let _ = stream_tx.send(Done::Stream(streams::stream(conn, attached, env)));
        });
        if let Err(e) = start(cli, &id) {
            let _ = stream_socket.shutdown(std::net::Shutdown::Both);
            let _ = streamer.join();
            if container.auto_remove {
                status.status();
            } else {
                stop(&wait_socket);
            }
            return Err(super::status_error(cli, "run", e.message()));
        }
        scope.spawn(move || {
            let _ = tx.send(Done::Status(status.outcome()));
        });
        if tty && streams::STDOUT.is_terminal() {
            let api = cli.api()?.clone();
            signals.monitor_size(&api, &id, false)?;
        }
        let first = rx.recv().map_err(|_| Failure::general("the stream ended without a result"))?;
        match first {
            Done::Stream(Ok(Ended::Detached)) => {
                stop(&wait_socket);
                Ok(())
            }
            Done::Stream(Err(e)) => {
                stop(&wait_socket);
                Err(e)
            }
            Done::Stream(Ok(Ended::Finished)) => loop {
                match rx.recv() {
                    Ok(Done::Status(outcome)) => break lifecycle::exit_with(lifecycle::status_of(outcome)),
                    Ok(Done::Stream(_)) => continue,
                    Err(_) => break Ok(()),
                }
            },
            Done::Status(outcome) => {
                if !attached.stdout && attached.stderr.is_none() {
                    let _ = stream_socket.shutdown(std::net::Shutdown::Both);
                }
                let _ = streamer.join();
                lifecycle::exit_with(lifecycle::status_of(outcome))
            }
        }
    })
}

fn start(cli: &mut Cli, id: &str) -> Result<(), ApiError> {
    cli.api().map_err(|f| ApiError::Protocol(f.message))?.request("POST", &format!("/containers/{id}/start"), &Query::new(), RequestBody::Empty).map(|_| ())
}
