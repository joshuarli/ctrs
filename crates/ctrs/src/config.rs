//! The engine's typed configuration.
//!
//! `vm.json` (the VM's CPUs and memory, written by the
//! `PUT /ctrs/resources` API) and the `CTRS_*` environment that overrides
//! it are read here and nowhere else. Network mode and policy have no
//! configuration surface and are deliberately absent.
//!

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Resources {
    pub cpus: Option<u64>,
    pub memory_mib: Option<u64>,
    #[serde(rename = "registry-mirrors", skip_serializing_if = "Option::is_none")]
    pub registry_mirrors: Option<Vec<String>>,
    #[serde(rename = "insecure-registries", skip_serializing_if = "Option::is_none")]
    pub insecure_registries: Option<Vec<String>>,
}

impl Resources {
    /// `~/.local/share/ctrs/vm.json` (`CTRS_STATE_DIR` moves the diag state dir).
    pub fn path() -> Option<PathBuf> {
        super::diag::state_dir().map(|d| d.join("vm.json"))
    }

    /// Reads the file; missing or corrupt means defaults (as before).
    pub fn load() -> Resources {
        Resources::path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Writes the file atomically (tmp + rename), readable only by the user.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = Resources::path() else {
            return Err(io::Error::other("HOME is not set"));
        };
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self).map_err(io::Error::other)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &path)
    }
}

pub fn registry_mirrors() -> io::Result<Vec<String>> {
    list("CTRS_REGISTRY_MIRRORS", "registry-mirrors")
}

pub fn insecure_registries() -> io::Result<Vec<String>> {
    list("CTRS_INSECURE_REGISTRIES", "insecure-registries")
}

/// A list from the environment, divided by commas, else from `vm.json`.
fn list(variable: &str, key: &str) -> io::Result<Vec<String>> {
    match std::env::var(variable) {
        Ok(value) if value.is_empty() => return Ok(Vec::new()),
        Ok(value) => return Ok(value.split(',').map(|v| v.trim().to_owned()).collect()),
        Err(std::env::VarError::NotPresent) => {}
        Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
    }
    let Some(value) = Resources::path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else {
        return Ok(Vec::new());
    };
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(values) => serde_json::from_value(values.clone()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{key}: {e}"))),
    }
}

/// `~/.local/share/ctrs/run/docker.sock`, beside OrbStack's `~/.orbstack/run/docker.sock`;
/// `CTRS_SOCKET` overrides it.
pub fn socket() -> io::Result<PathBuf> {
    if let Some(s) = std::env::var_os("CTRS_SOCKET") {
        return Ok(PathBuf::from(s));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| io::Error::other("HOME is not set"))?;
    Ok(home.join(".local/share/ctrs").join("run/docker.sock"))
}

/// The lifecycle pidfile for one socket: `<socket>.pid`, not a fixed name
/// beside it. Distinct endpoints in one directory own distinct pidfiles,
/// so one engine can never claim another's lifecycle metadata.
pub fn pidfile(socket: &std::path::Path) -> PathBuf {
    let mut name = socket.as_os_str().to_owned();
    name.push(".pid");
    PathBuf::from(name)
}

/// Where the kernel, initramfs and data-disk template live: `CTRS_GUEST_DIR`
/// overrides; else `guest/out` of the checkout the
/// binary was built in, following links from PATH to the real file; else
/// `~/.local/share/ctrs/guest`, where an installed release keeps them.
#[cfg(target_os = "macos")]
pub fn guest_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CTRS_GUEST_DIR") {
        return PathBuf::from(d);
    }
    let exe = std::env::current_exe().ok().map(|e| e.canonicalize().unwrap_or(e));
    exe.as_ref()
        .and_then(|e| e.ancestors().find(|d| d.join("Cargo.lock").is_file() && d.join("guest").is_dir()))
        .map(|r| r.join("guest/out"))
        .unwrap_or_else(installed_guest_dir)
}

#[cfg(target_os = "macos")]
fn installed_guest_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".local/share/ctrs/guest")
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn vm_json_round_trip() {
        let r = Resources { cpus: Some(4), memory_mib: Some(4096), ..Resources::default() };
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(json, r#"{"cpus":4,"memory_mib":4096}"#);
        let back: Resources = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
        // Empty file semantics: an empty object means defaults.
        let empty: Resources = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Resources::default());
        // Unknown keys are ignored, like the JSON reader did.
        let extra: Resources = serde_json::from_str(r#"{"cpus":2,"mystery":true}"#).unwrap();
        assert_eq!(extra.cpus, Some(2));
    }

    #[test]
    fn missing_file_is_defaults() {
        let back: Resources = serde_json::from_slice(b"").unwrap_or_default();
        assert_eq!(back, Resources::default());
    }

    #[test]
    fn vm_json_preserves_registry_settings_with_resources() {
        let mut settings: Resources = serde_json::from_str(r#"{"cpus":2,"registry-mirrors":["http://localhost:5000"],"insecure-registries":["nas:5000"]}"#).unwrap();
        settings.cpus = Some(4);
        let saved = serde_json::to_string(&settings).unwrap();
        let restored: Resources = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.registry_mirrors, Some(vec!["http://localhost:5000".into()]));
        assert_eq!(restored.insecure_registries, Some(vec!["nas:5000".into()]));
        assert_eq!(restored.cpus, Some(4));
    }
}
