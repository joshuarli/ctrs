//! Proxies, for networks that need one. Settings → Network picks the mode
//! (`~/.local/share/ctrs/proxy.json`): the system's own settings (the default: macOS's;
//! on Windows, Windows' as ctrs-win sends them; on a Linux host, the proxy
//! variables), a custom proxy, or none. Image pulls, pushes, search and login go through it, and
//! when "pass to containers" is on, new containers get `HTTP_PROXY`,
//! `HTTPS_PROXY` and `NO_PROXY`, as Docker Desktop does. VPNs need nothing
//! here: container traffic leaves through macOS's own networking.

use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::sync::Mutex;

use serde_json::{Value, json};

/// The proxy in effect: URLs for http and https, and the hosts that skip it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Effective {
    pub http: Option<String>,
    pub https: Option<String>,
    pub no_proxy: Vec<String>,
    /// macOS uses a PAC file, which ctrs does not run.
    pub pac: bool,
}

pub fn path() -> Option<PathBuf> {
    super::state_dir().ok().map(|d| d.join("proxy.json"))
}

pub fn settings() -> Value {
    let saved = path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
    json!({
        "mode": saved["mode"].as_str().filter(|m| ["system", "custom", "none"].contains(m)).unwrap_or("system"),
        "http": saved["http"].as_str().unwrap_or(""),
        "https": saved["https"].as_str().unwrap_or(""),
        "no_proxy": saved["no_proxy"].as_str().unwrap_or(""),
        "containers": saved["containers"].as_bool().unwrap_or(false),
    })
}

pub fn save(v: &Value) -> std::io::Result<()> {
    let path = path().ok_or_else(|| std::io::Error::other("HOME is not set"))?;
    let tmp = path.with_extension("json.tmp");
    super::write_private(&tmp, v.to_string().as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(())
}

/// The last answer and the settings it came from, so a burst of layer
/// downloads asks `scutil` once, and changed settings apply at once.
static CACHE: Mutex<Option<(Instant, Value, Effective)>> = Mutex::new(None);

pub fn effective() -> Effective {
    let s = settings();
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, from, e)) = c.as_ref()
        && at.elapsed() < Duration::from_secs(10) && *from == s {
            return e.clone();
        }
    let list = |v: &str| v.split([',', ' ']).map(str::trim).filter(|x| !x.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    let url = |v: &str| (!v.trim().is_empty()).then(|| if v.contains("://") { v.trim().to_owned() } else { format!("http://{}", v.trim()) });
    let e = match s["mode"].as_str() {
        Some("custom") => Effective { http: url(s["http"].as_str().unwrap_or("")), https: url(s["https"].as_str().unwrap_or("")).or_else(|| url(s["http"].as_str().unwrap_or(""))), no_proxy: list(s["no_proxy"].as_str().unwrap_or("")), pac: false },
        Some("none") => Effective::default(),
        _ => system(),
    };
    *c = Some((Instant::now(), s, e.clone()));
    e
}

/// The host's own settings when the daemon runs in WSL2: ctrs-win reads
/// Windows' and sends them (`PUT /ctrs/proxy/system`).
static HOST: Mutex<Option<Effective>> = Mutex::new(None);

pub fn set_host(e: Effective) {
    *HOST.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Windows' settings if ctrs-win sent them, else this machine's proxy
/// variables, as Linux programs take them.
#[cfg(not(target_os = "macos"))]
fn system() -> Effective {
    if let Some(e) = HOST.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return e;
    }
    let var = |k: &str| std::env::var(k).or_else(|_| std::env::var(k.to_ascii_lowercase())).ok().filter(|v| !v.trim().is_empty());
    let no_proxy = var("NO_PROXY").map(|v| v.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_owned).collect()).unwrap_or_default();
    Effective { http: var("HTTP_PROXY"), https: var("HTTPS_PROXY"), no_proxy, pac: false }
}

/// macOS's proxy settings for the current network, from `scutil --proxy`.
#[cfg(target_os = "macos")]
fn system() -> Effective {
    let Ok(out) = std::process::Command::new("/usr/sbin/scutil").arg("--proxy").output() else { return Effective::default() };
    parse_scutil(&String::from_utf8_lossy(&out.stdout))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_scutil(text: &str) -> Effective {
    let field = |k: &str| {
        text.lines().find_map(|l| {
            let (key, v) = l.split_once(" : ")?;
            (key.trim() == k).then(|| v.trim().to_owned())
        })
    };
    let proxy = |kind: &str| {
        (field(&format!("{kind}Enable")).as_deref() == Some("1")).then_some(())?;
        let host = field(&format!("{kind}Proxy"))?;
        let port = field(&format!("{kind}Port")).unwrap_or_else(|| "8080".into());
        Some(format!("http://{host}:{port}"))
    };
    // ExceptionsList : <array> { 0 : *.local ... }
    let mut no_proxy = Vec::new();
    let mut inside = false;
    for l in text.lines() {
        if l.contains("ExceptionsList") {
            inside = true;
        } else if inside && l.trim() == "}" {
            inside = false;
        } else if inside
            && let Some((_, v)) = l.split_once(" : ") {
                no_proxy.push(v.trim().to_owned());
            }
    }
    Effective { http: proxy("HTTP"), https: proxy("HTTPS"), no_proxy, pac: field("ProxyAutoConfigEnable").as_deref() == Some("1") }
}

/// For ctrs-image: the proxies registry requests use, chosen by the
/// request's scheme as Docker's daemon chooses them.
pub fn for_registry() -> ctrs_image::http_client::Proxies {
    let e = effective();
    ctrs_image::http_client::Proxies::new(e.http.as_deref().unwrap_or(""), e.https.as_deref().unwrap_or(""), &e.no_proxy.join(","), false)
}

/// The proxy that a pull from `registry` goes through, without a password,
/// for messages. Registries are https.
pub fn shown(registry: &str) -> Option<String> {
    let e = effective();
    let url = format!("https://{registry}/");
    ctrs_image::goes_through_proxy(&url).then_some(e.https?).map(without_password)
}

/// moby's `maskCredentials`: a proxy's name and password as `xxxxx`.
pub fn masked(url: String) -> String {
    let start = url.find("://").map_or(0, |i| i + 3);
    let bare = without_password(url.clone());
    if bare == url { url } else { format!("{}xxxxx:xxxxx@{}", &bare[..start], &bare[start..]) }
}

fn without_password(url: String) -> String {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..].find('/').map_or(url.len(), |i| start + i);
    match url[start..end].rfind('@') {
        Some(at) => format!("{}{}", &url[..start], &url[start + at + 1..]),
        None => url,
    }
}

/// The variables a new container gets when "pass to containers" is on. A
/// proxy on this Mac's loopback is `host.docker.internal` from inside.
pub fn container_env() -> Vec<String> {
    if settings()["containers"] != true {
        return Vec::new();
    }
    let e = effective();
    let inside = |u: &str| u.replace("://127.0.0.1", "://host.docker.internal").replace("://localhost", "://host.docker.internal");
    let mut env = Vec::new();
    for (k, v) in [("HTTP_PROXY", e.http.as_deref()), ("HTTPS_PROXY", e.https.as_deref().or(e.http.as_deref()))] {
        if let Some(v) = v {
            env.push(format!("{k}={}", inside(v)));
            env.push(format!("{}={}", k.to_ascii_lowercase(), inside(v)));
        }
    }
    if !env.is_empty() {
        let mut skip = e.no_proxy.clone();
        skip.extend(["localhost", "127.0.0.1", ".ctrs.local", ".ctrs.localhost", "host.docker.internal"].map(str::to_owned));
        let skip = skip.join(",");
        env.push(format!("NO_PROXY={skip}"));
        env.push(format!("no_proxy={skip}"));
    }
    env
}

pub fn report() -> Value {
    let e = effective();
    json!({"settings": settings(), "effective": {"http": e.http, "https": e.https, "no_proxy": e.no_proxy, "pac": e.pac}})
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_proxy_is_shown_without_its_password() {
        let shown = |u: &str| super::without_password(u.into());
        assert_eq!(shown("http://me:se@cret@127.0.0.1:7892"), "http://127.0.0.1:7892");
        assert_eq!(shown("me:pw@proxy.corp:3128"), "proxy.corp:3128");
        assert_eq!(shown("http://proxy.corp:3128/a@b"), "http://proxy.corp:3128/a@b");
        let masked = |u: &str| super::masked(u.into());
        assert_eq!(masked("http://me:se@cret@127.0.0.1:7892"), "http://xxxxx:xxxxx@127.0.0.1:7892");
        assert_eq!(masked("proxy.corp:3128"), "proxy.corp:3128");
    }

    #[test]
    fn reads_scutil() {
        let text = "<dictionary> {\n  ExceptionsList : <array> {\n    0 : *.local\n    1 : 169.254/16\n  }\n  FTPPassive : 1\n  HTTPEnable : 1\n  HTTPPort : 3128\n  HTTPProxy : proxy.corp\n  HTTPSEnable : 1\n  HTTPSPort : 3129\n  HTTPSProxy : proxy.corp\n}\n";
        let e = super::parse_scutil(text);
        assert_eq!(e.http.as_deref(), Some("http://proxy.corp:3128"));
        assert_eq!(e.https.as_deref(), Some("http://proxy.corp:3129"));
        assert_eq!(e.no_proxy, ["*.local", "169.254/16"]);
        assert!(!e.pac);
        let none = super::parse_scutil("<dictionary> {\n  ExceptionsList : <array> {\n    0 : *.local\n  }\n  FTPPassive : 1\n}\n");
        assert_eq!((none.http, none.https), (None, None));
    }
}
