//! A registry's certificate directory, as Docker CLI 29.10.0's
//! `internal/registry` reads it (`CertsDir`, `hostCertsDir`,
//! `loadTLSConfig`): its `.crt` files are trusted besides the platform's
//! roots, and each `.cert` with its `.key` is a client certificate.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::path::PathBuf;

use ctrs_image::http_client::ClientIdentity;
use ctrs_image::http_client::KeyPairError;
use ctrs_image::http_client::TlsSettings;

use super::Environment;

/// `CertsDir`: `/etc/docker/certs.d`, or under rootlesskit on Linux
/// `docker/certs.d` in the user's configuration directory.
pub fn certs_dir(env: &Environment) -> PathBuf {
    let system = PathBuf::from("/etc/docker/certs.d");
    if !cfg!(target_os = "linux") || env.get_os("ROOTLESSKIT_STATE_DIR").is_none() {
        return system;
    }
    let config_home = match env.get_os("XDG_CONFIG_HOME") {
        Some(dir) if Path::new(dir).is_absolute() => PathBuf::from(dir),
        Some(_) => return system,
        None => match env.get_os("HOME") {
            Some(home) => Path::new(home).join(".config"),
            None => return system,
        },
    };
    config_home.join("docker").join("certs.d")
}

/// What the engine trusts and presents besides the platform's roots at the
/// registry `host[:port]`: Docker's directory, and on a Mac also the one in
/// the user's home that Docker Desktop reads.
///
/// # Errors
///
/// As [`load`].
pub fn of_registry(host: &str) -> Result<Option<TlsSettings>, String> {
    let env = Environment::capture();
    let mut dirs = vec![certs_dir(&env)];
    if cfg!(target_os = "macos") && let Some(home) = env.get_os("HOME") {
        dirs.push(Path::new(home).join(".docker/certs.d"));
    }
    from_dirs(&dirs, host)
}

fn from_dirs(dirs: &[PathBuf], host: &str) -> Result<Option<TlsSettings>, String> {
    let mut settings = TlsSettings::default();
    for dir in dirs {
        load(&dir.join(host), &mut settings)?;
    }
    Ok((!settings.adds_nothing()).then_some(settings))
}

/// `loadTLSConfig` of `dir`, the directory of one `host[:port]`: a missing
/// directory adds nothing.
///
/// # Errors
///
/// Go's words for a directory or file that cannot be read, a client
/// certificate without its key or a key without its certificate, and a
/// pair `tls.LoadX509KeyPair` refuses.
pub fn load(dir: &Path, settings: &mut TlsSettings) -> Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(path_error("open", dir, &e)),
    };
    let mut names: Vec<OsString> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| path_error("readdirent", dir, &e))?;
        names.push(entry.file_name());
    }
    names.sort();
    for name in &names {
        let path = dir.join(name);
        let shown = |n: &OsStr| n.to_string_lossy().into_owned();
        match Path::new(name).extension().map(OsStr::as_bytes) {
            Some(b"crt") => {
                settings.append_roots_pem(&read(&path)?);
            }
            Some(b"cert") => {
                let key = sibling(name, ".cert", ".key");
                if !names.contains(&key) {
                    return Err(format!("missing key {} for client certificate {}. CA certificates must use the extension .crt", shown(&key), shown(name)));
                }
                let identity = ClientIdentity::from_pem(&read(&path)?, &read(&dir.join(&key))?).map_err(|e| key_pair_text(&e))?;
                settings.add_identity(identity);
            }
            Some(b"key") => {
                let cert = sibling(name, ".key", ".cert");
                if !names.contains(&cert) {
                    return Err(format!("missing client certificate {} for key {}", shown(&cert), shown(name)));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `name` with its extension `from` replaced by `to`, byte for byte.
fn sibling(name: &OsStr, from: &str, to: &str) -> OsString {
    let bytes = name.as_bytes();
    let mut out = bytes[..bytes.len() - from.len()].to_vec();
    out.extend_from_slice(to.as_bytes());
    OsString::from_vec(out)
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| path_error(if path.is_dir() { "read" } else { "open" }, path, &e))
}

/// An `*fs.PathError`'s text.
fn path_error(op: &str, path: &Path, error: &std::io::Error) -> String {
    format!("{op} {}: {}", path.display(), super::errno_text(error))
}

/// `tls.X509KeyPair`'s words for each refusal.
pub fn key_pair_text(error: &KeyPairError) -> String {
    match error {
        KeyPairError::NoCertificatePem => "tls: failed to find any PEM data in certificate input".to_owned(),
        KeyPairError::KeyInCertificateInput => "tls: failed to find certificate PEM data in certificate input, but did find a private key; PEM inputs may have been switched".to_owned(),
        KeyPairError::NoCertificateBlock(kinds) => format!("tls: failed to find \"CERTIFICATE\" PEM block in certificate input after skipping PEM blocks of the following types: [{}]", kinds.join(" ")),
        KeyPairError::NoKeyPem => "tls: failed to find any PEM data in key input".to_owned(),
        KeyPairError::CertificateInKeyInput => "tls: found a certificate rather than a key in the PEM for the private key".to_owned(),
        KeyPairError::NoKeyBlock(kinds) => format!("tls: failed to find PEM block with type ending in \"PRIVATE KEY\" in key input after skipping PEM blocks of the following types: [{}]", kinds.join(" ")),
        KeyPairError::MalformedCertificate => "x509: malformed certificate".to_owned(),
        KeyPairError::UnparsableKey => "tls: failed to parse private key".to_owned(),
        KeyPairError::KeyTypeMismatch => "tls: private key type does not match public key type".to_owned(),
        KeyPairError::KeyMismatch => "tls: private key does not match public key".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Environment {
        Environment::from_pairs(pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())))
    }

    #[test]
    fn the_directory_is_dockers_for_the_platform() {
        assert_eq!(certs_dir(&env(&[("HOME", "/home/u")])), PathBuf::from("/etc/docker/certs.d"));
        let rootless = certs_dir(&env(&[("ROOTLESSKIT_STATE_DIR", "/run/r"), ("HOME", "/home/u")]));
        let xdg = certs_dir(&env(&[("ROOTLESSKIT_STATE_DIR", "/run/r"), ("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/u")]));
        let relative = certs_dir(&env(&[("ROOTLESSKIT_STATE_DIR", "/run/r"), ("XDG_CONFIG_HOME", "cfg")]));
        if cfg!(target_os = "linux") {
            assert_eq!(rootless, PathBuf::from("/home/u/.config/docker/certs.d"));
            assert_eq!(xdg, PathBuf::from("/cfg/docker/certs.d"));
        } else {
            assert_eq!(rootless, PathBuf::from("/etc/docker/certs.d"));
            assert_eq!(xdg, PathBuf::from("/etc/docker/certs.d"));
        }
        assert_eq!(relative, PathBuf::from("/etc/docker/certs.d"));
    }

    #[test]
    fn a_registry_without_certificates_adds_none() {
        let dir = std::env::temp_dir().join(format!("ctrs-certs-none-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("empty.example:5000")).unwrap();
        let dirs = [dir.join("missing"), dir.clone()];
        for host in ["empty.example:5000", "other.example"] {
            assert!(from_dirs(&dirs, host).unwrap().is_none(), "{host}");
        }
        std::fs::write(dir.join("empty.example:5000/client.cert"), "x").unwrap();
        assert!(from_dirs(&dirs, "empty.example:5000").unwrap_err().starts_with("missing key client.key"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unpaired_files_are_refused_in_dockers_words() {
        let dir = std::env::temp_dir().join(format!("ctrs-certs-d-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = TlsSettings::default();
        assert_eq!(load(&dir.join("missing"), &mut settings), Ok(()));
        std::fs::write(dir.join("client.key"), "x").unwrap();
        assert_eq!(load(&dir, &mut settings), Err("missing client certificate client.cert for key client.key".to_owned()));
        std::fs::remove_file(dir.join("client.key")).unwrap();
        std::fs::write(dir.join("client.cert"), "x").unwrap();
        assert_eq!(load(&dir, &mut settings), Err("missing key client.key for client certificate client.cert. CA certificates must use the extension .crt".to_owned()));
        std::fs::write(dir.join("client.key"), "x").unwrap();
        assert_eq!(load(&dir, &mut settings), Err("tls: failed to find any PEM data in certificate input".to_owned()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
