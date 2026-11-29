//! The context store under `<config>/contexts`, as Docker CLI 29.10.0's
//! `cli/context/store` keeps it: `meta/<sha256 of the name>/meta.json`
//! and `tls/<sha256 of the name>/<endpoint>/<file>`. Reading types the
//! metadata as Docker does, with its errors; writing produces Docker's
//! `json.Marshal` bytes; export and import are its archive formats.

use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;

use super::archive;
use super::commands::tar;
use super::endpoint::DEFAULT_CONTEXT;
use super::value::json_string;
use super::value::parse_json;
use super::value::Value;

/// The endpoint name Docker's endpoint metadata is stored under.
pub const DOCKER_ENDPOINT: &str = "docker";

/// What `GetDockerContext` reports for the default context.
pub const DEFAULT_DESCRIPTION: &str = "Current DOCKER_HOST based configuration";

/// `store.Import`'s limit on what it reads.
const IMPORT_LIMIT: usize = 10 << 20;

/// A context's directory name: the SHA-256 of its name.
pub fn id(name: &str) -> String {
    sha2::Sha256::digest(name.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `store.ValidateContextName`.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("context name cannot be empty".to_owned());
    }
    if name == DEFAULT_CONTEXT {
        return Err("\"default\" is a reserved context name".to_owned());
    }
    let b = name.as_bytes();
    let valid = b.len() >= 2 && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'+' | b'-'));
    if !valid {
        return Err(format!("context name {} is invalid, names are validated against regexp \"^[a-zA-Z0-9][a-zA-Z0-9_.+-]+$\"", super::opts::go_quote(name)));
    }
    Ok(())
}

/// A failed read; `not_found` when there is no such context.
#[derive(Debug)]
pub struct Error {
    pub message: String,
    pub not_found: bool,
}

/// Docker's endpoint metadata (`EndpointMetaBase`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DockerEndpoint {
    pub host: String,
    pub skip_tls_verify: bool,
}

impl DockerEndpoint {
    fn marshal(&self, out: &mut String) {
        out.push('{');
        if !self.host.is_empty() {
            out.push_str("\"Host\":");
            json_string(out, &self.host, true);
            out.push(',');
        }
        out.push_str(if self.skip_tls_verify { "\"SkipTLSVerify\":true}" } else { "\"SkipTLSVerify\":false}" });
    }
}

/// One endpoint of a context, as the typed store decodes it: Docker's as
/// its type (`None` for JSON null), any other as the JSON it holds.
#[derive(Clone, Debug)]
pub enum Endpoint {
    Docker(Option<DockerEndpoint>),
    Other(Value),
}

/// `command.DockerContext`: the description and whatever else the
/// metadata holds.
#[derive(Clone, Debug, Default)]
pub struct DockerContext {
    pub description: String,
    pub additional: Vec<(String, Value)>,
}

impl DockerContext {
    fn marshal(&self, out: &mut String) {
        let mut entries = self.additional.clone();
        entries.retain(|(k, _)| k != "Description");
        if !self.description.is_empty() {
            entries.push(("Description".to_owned(), Value::str(self.description.clone())));
        }
        out.push_str(&Value::Map(entries).marshal_any());
    }
}

/// `store.Metadata` with Docker's types: the context's own metadata
/// (`None` when it has none) and its endpoints by name.
#[derive(Clone, Debug, Default)]
pub struct Metadata {
    pub name: String,
    pub context: Option<DockerContext>,
    pub endpoints: Vec<(String, Endpoint)>,
}

impl Metadata {
    /// `json.Marshal(store.Metadata)`: empty fields left out, endpoints by
    /// name.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{");
        let mut first = true;
        let mut key = |out: &mut String, name: &str| {
            if !first {
                out.push(',');
            }
            first = false;
            out.push('"');
            out.push_str(name);
            out.push_str("\":");
        };
        if !self.name.is_empty() {
            key(&mut out, "Name");
            json_string(&mut out, &self.name, true);
        }
        if let Some(context) = &self.context {
            key(&mut out, "Metadata");
            context.marshal(&mut out);
        }
        if !self.endpoints.is_empty() {
            key(&mut out, "Endpoints");
            let mut endpoints: Vec<&(String, Endpoint)> = self.endpoints.iter().collect();
            endpoints.sort_by(|a, b| a.0.cmp(&b.0));
            out.push('{');
            for (i, (name, endpoint)) in endpoints.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_string(&mut out, name, true);
                out.push(':');
                match endpoint {
                    Endpoint::Docker(Some(docker)) => docker.marshal(&mut out),
                    Endpoint::Docker(None) => out.push_str("null"),
                    Endpoint::Other(value) => out.push_str(&value.marshal_any()),
                }
            }
            out.push('}');
        }
        out.push('}');
        out
    }

    /// `docker.EndpointFromContext`.
    pub fn docker(&self) -> Result<DockerEndpoint, String> {
        match self.endpoints.iter().find(|(name, _)| name == DOCKER_ENDPOINT) {
            None => Err("cannot find docker endpoint in context".to_owned()),
            Some((_, Endpoint::Docker(Some(docker)))) => Ok(docker.clone()),
            Some(_) => Err(format!("endpoint \"{DOCKER_ENDPOINT}\" is not of type EndpointMeta")),
        }
    }

    /// `GetDockerContext`'s description.
    pub fn description(&self) -> String {
        if self.name == DEFAULT_CONTEXT {
            return DEFAULT_DESCRIPTION.to_owned();
        }
        self.context.as_ref().map(|c| c.description.clone()).unwrap_or_default()
    }

    /// Sets the Docker endpoint, keeping the others.
    pub fn set_docker(&mut self, docker: DockerEndpoint) {
        self.endpoints.retain(|(name, _)| name != DOCKER_ENDPOINT);
        self.endpoints.push((DOCKER_ENDPOINT.to_owned(), Endpoint::Docker(Some(docker))));
    }
}

/// TLS files by name, with their contents.
pub type TlsFiles = Vec<(String, Vec<u8>)>;

/// One endpoint's TLS files: `(endpoint, files)`.
pub type TlsEndpoint = (String, TlsFiles);

/// A key of a Go struct, matched as `encoding/json` matches it: exactly,
/// else ignoring case.
fn field<'a>(entries: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    entries.iter().find(|(k, _)| k == name).or_else(|| entries.iter().find(|(k, _)| k.eq_ignore_ascii_case(name))).map(|(_, v)| v)
}

fn type_error(value: &Value, into: &str) -> String {
    format!("json: cannot unmarshal {} into {into}", value.json_kind())
}

/// `metadataStore.getByID` after the read: the untyped pass, then the
/// metadata and each endpoint with its type. Docker meets the endpoints
/// in Go's random map order; they are read here by name.
fn parse_stored(bytes: &[u8]) -> Result<Metadata, String> {
    let root = match parse_json(bytes).map_err(|e| e.0)? {
        Value::Map(entries) => entries,
        Value::Nil => Vec::new(),
        other => return Err(type_error(&other, "Go value of type store.untypedContextMetadata")),
    };
    for (key, value) in &root {
        if key.eq_ignore_ascii_case("Name") && !matches!(value, Value::Str(_) | Value::Nil) {
            return Err(type_error(value, "Go struct field untypedContextMetadata.Name of type string"));
        }
        if key.eq_ignore_ascii_case("Endpoints") && !matches!(value, Value::Map(_) | Value::Nil) {
            return Err(type_error(value, "Go struct field untypedContextMetadata.Endpoints of type map[string]jsontext.Value"));
        }
    }
    let mut meta = Metadata { name: field(&root, "Name").map(|n| n.text().to_owned()).unwrap_or_default(), ..Metadata::default() };
    match field(&root, "Metadata") {
        None | Some(Value::Nil) => {}
        Some(Value::Map(entries)) => {
            let description = entries.iter().find(|(k, _)| k == "Description").map(|(_, v)| v.text().to_owned()).unwrap_or_default();
            let additional = entries.iter().filter(|(k, _)| k != "Description").cloned().collect();
            meta.context = Some(DockerContext { description, additional });
        }
        Some(other) => return Err(type_error(other, "Go value of type map[string]interface {}")),
    }
    let mut endpoints = match field(&root, "Endpoints") {
        Some(Value::Map(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    endpoints.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, value) in endpoints {
        let endpoint = if name == DOCKER_ENDPOINT {
            match &value {
                Value::Nil => Endpoint::Docker(None),
                Value::Map(fields) => {
                    let host = match field(fields, "Host") {
                        None | Some(Value::Nil) => String::new(),
                        Some(Value::Str(h)) => h.clone(),
                        Some(other) => return Err(type_error(other, "Go struct field EndpointMetaBase.Host of type string")),
                    };
                    let skip_tls_verify = match field(fields, "SkipTLSVerify") {
                        None | Some(Value::Nil) => false,
                        Some(Value::Bool(b)) => *b,
                        Some(other) => return Err(type_error(other, "Go struct field EndpointMetaBase.SkipTLSVerify of type bool")),
                    };
                    Endpoint::Docker(Some(DockerEndpoint { host, skip_tls_verify }))
                }
                other => return Err(type_error(other, "Go value of type context.EndpointMetaBase")),
            }
        } else {
            match &value {
                Value::Nil | Value::Map(_) => Endpoint::Other(value.clone()),
                other => return Err(type_error(other, "Go value of type map[string]interface {}")),
            }
        };
        meta.endpoints.push((name, endpoint));
    }
    Ok(meta)
}

/// The context store of one config directory.
pub struct Store {
    meta_root: PathBuf,
    tls_root: PathBuf,
}

impl Store {
    pub fn new(config_dir: &Path) -> Store {
        let root = config_dir.join("contexts");
        Store { meta_root: root.join("meta"), tls_root: root.join("tls") }
    }

    pub fn meta_dir(&self, name: &str) -> PathBuf {
        self.meta_root.join(id(name))
    }

    pub fn tls_dir(&self, name: &str) -> PathBuf {
        self.tls_root.join(id(name))
    }

    fn read(dir: &Path) -> Result<Metadata, Error> {
        let file = dir.join("meta.json");
        let bytes = std::fs::read(&file).map_err(|e| {
            let not_found = e.kind() == io::ErrorKind::NotFound;
            let open = format!("open {}: {}", file.display(), super::errno_text(&e));
            Error { message: if not_found { format!("context not found: {open}") } else { open }, not_found }
        })?;
        parse_stored(&bytes).map_err(|e| Error { message: format!("parsing {}: {e}", file.display()), not_found: false })
    }

    /// `GetMetadata`, errors prefixed with the context's name.
    pub fn get(&self, name: &str) -> Result<Metadata, Error> {
        Self::read(&self.meta_dir(name)).map_err(|e| Error { message: format!("context \"{name}\": {}", e.message), not_found: e.not_found })
    }

    /// Every stored context, in natural name order. A directory whose
    /// `meta.json` went away while listing is skipped.
    pub fn list(&self) -> Result<Vec<Metadata>, String> {
        let mut dirs = Vec::new();
        collect_meta_dirs(&self.meta_root, &mut dirs);
        let mut out = Vec::new();
        for dir in dirs {
            match Self::read(&dir) {
                Ok(meta) => out.push(meta),
                Err(e) if e.not_found => continue,
                Err(e) => return Err(format!("failed to read metadata: {}", e.message)),
            }
        }
        out.sort_by(|a, b| super::opts::natural_cmp(&a.name, &b.name));
        Ok(out)
    }

    /// `createOrUpdate`: the directory, then `meta.json` written atomically
    /// with mode 0644.
    pub fn write(&self, name: &str, json: &str) -> Result<(), String> {
        let dir = self.meta_dir(name);
        create_dirs(&dir, 0o755)?;
        archive::write_file(&dir.join("meta.json"), json.as_bytes(), 0o644)
    }

    /// `Remove`: the metadata, then the TLS files.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        remove_all(&self.meta_dir(name)).map_err(|e| format!("failed to remove context {name}: failed to remove metadata: {e}"))?;
        remove_all(&self.tls_dir(name)).map_err(|e| format!("failed to remove context {name}: failed to remove TLS data: {e}"))
    }

    /// `ListTLSFiles`: each endpoint directory and its file names, sorted.
    pub fn tls_files(&self, name: &str) -> Result<Vec<(String, Vec<String>)>, String> {
        let dir = self.tls_dir(name);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("failed to list TLS files for context {name}: open {}: {}", dir.display(), super::errno_text(&e))),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let endpoint = entry.file_name().to_string_lossy().into_owned();
            let files = match std::fs::read_dir(entry.path()) {
                Ok(files) => files,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("failed to list TLS files for endpoint {endpoint}: open {}: {}", entry.path().display(), super::errno_text(&e))),
            };
            let mut names: Vec<String> = files.flatten().filter(|f| !f.file_type().is_ok_and(|t| t.is_dir())).map(|f| f.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            out.push((endpoint, names));
        }
        out.sort();
        Ok(out)
    }

    /// Every TLS file of a context, with its contents.
    pub fn tls_data(&self, name: &str) -> Result<Vec<TlsEndpoint>, String> {
        let mut out = Vec::new();
        for (endpoint, files) in self.tls_files(name)? {
            let mut data = Vec::new();
            for file in files {
                let path = self.tls_dir(name).join(&endpoint).join(&file);
                let bytes = std::fs::read(&path).map_err(|e| {
                    if e.kind() == io::ErrorKind::NotFound {
                        format!("TLS data for {name}/{endpoint}/{file} does not exist")
                    } else {
                        format!("failed to read TLS data for endpoint {endpoint}: open {}: {}", path.display(), super::errno_text(&e))
                    }
                })?;
                data.push((file, bytes));
            }
            out.push((endpoint, data));
        }
        Ok(out)
    }

    fn write_tls(&self, name: &str, endpoint: &str, file: &str, data: &[u8]) -> Result<(), String> {
        if let Some(contexts) = self.tls_root.parent() {
            create_dirs(contexts, 0o755)?;
        }
        let dir = self.tls_dir(name).join(endpoint);
        create_dirs(&dir, 0o700)?;
        archive::write_file(&dir.join(file), data, 0o600)
    }

    /// `ResetTLSMaterial`: every TLS file of the context replaced.
    pub fn reset_tls(&self, name: &str, endpoints: &[TlsEndpoint]) -> Result<(), String> {
        remove_all(&self.tls_dir(name)).map_err(|e| format!("failed to remove TLS data: {e}"))?;
        for (endpoint, files) in endpoints {
            for (file, data) in files {
                self.write_tls(name, endpoint, file, data)?;
            }
        }
        Ok(())
    }

    /// `ResetEndpointTLSMaterial`: one endpoint's TLS files replaced.
    pub fn reset_endpoint_tls(&self, name: &str, endpoint: &str, files: &[(String, Vec<u8>)]) -> Result<(), String> {
        remove_all(&self.tls_dir(name).join(endpoint)).map_err(|e| format!("failed to remove TLS data for endpoint {endpoint}: {e}"))?;
        for (file, data) in files {
            self.write_tls(name, endpoint, file, data)?;
        }
        Ok(())
    }
}

fn collect_meta_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        if path.join("meta.json").is_file() {
            out.push(path.clone());
        }
        collect_meta_dirs(&path, out);
    }
}

/// `os.MkdirAll`: missing directories made with `mode`, before the umask.
fn create_dirs(dir: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(mode).create(dir).map_err(|e| format!("mkdir {}: {}", dir.display(), super::errno_text(&e)))
}

/// `os.RemoveAll`: a missing path is no error.
fn remove_all(path: &Path) -> Result<(), String> {
    let removed = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    removed.map_err(|e| format!("unlinkat {}: {}", path.display(), super::errno_text(&e)))
}

/// `store.Export`'s archive: `meta.json`, a `tls` directory, each
/// endpoint's directory and files, as Go's `archive/tar` writes them.
/// Docker closes the pipe before the tar writer, so the archive has no
/// end blocks and its last file no padding; this keeps those bytes.
pub fn export_archive(meta_json: &str, tls: &[TlsEndpoint]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pad = 0;
    let mut entry = |out: &mut Vec<u8>, name: &str, kind: tar::Kind, mode: u32, data: &[u8]| {
        out.resize(out.len() + pad, 0);
        let header = tar::Header { name: name.as_bytes().to_vec(), linkname: Vec::new(), kind, mode, uid: 0, gid: 0, size: data.len() as u64, mtime: (0, 0), atime: None, devmajor: 0, devminor: 0, xattrs: Vec::new() };
        out.extend_from_slice(&tar::encode(&header));
        out.extend_from_slice(data);
        pad = (512 - data.len() % 512) % 512;
    };
    entry(&mut out, "meta.json", tar::Kind::Regular, 0o644, meta_json.as_bytes());
    entry(&mut out, "tls", tar::Kind::Dir, 0o700, &[]);
    for (endpoint, files) in tls {
        entry(&mut out, &format!("tls/{endpoint}"), tar::Kind::Dir, 0o700, &[]);
        for (file, data) in files {
            entry(&mut out, &format!("tls/{endpoint}/{file}"), tar::Kind::Regular, 0o600, data);
        }
    }
    out
}

/// What an archive given to `context import` holds, read in full before
/// anything is written.
pub struct Imported {
    pub meta: Value,
    pub tls: Vec<TlsEndpoint>,
}

/// `limitedReader`: reading past `IMPORT_LIMIT` bytes fails.
struct Limited<R> {
    inner: R,
    left: i64,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left < 0 {
            return Err(io::Error::other("read exceeds the defined limit"));
        }
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.left as usize + 1);
        let n = self.inner.read(&mut buf[..want])?;
        self.left -= n as i64;
        Ok(n)
    }
}

/// `isValidFilePath`.
fn check_path(path: &str) -> Result<(), String> {
    if path != "meta.json" && !path.starts_with("tls/") {
        return Err(format!("{path}: unexpected context file"));
    }
    if clean(path) != path {
        return Err(format!("{path}: unexpected path format"));
    }
    if path.contains('\\') {
        return Err(format!("{path}: unexpected '\\' in path"));
    }
    Ok(())
}

/// Go's `path.Clean`.
fn clean(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            p => parts.push(p),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

/// `importEndpointTLS`: a `tls/ENDPOINT/FILE` entry.
fn add_tls(tls: &mut Vec<TlsEndpoint>, path: &str, data: Vec<u8>) -> Result<(), String> {
    let rest = &path["tls/".len()..];
    let Some((endpoint, file)) = rest.split_once('/') else { return Err("archive format is invalid".to_owned()) };
    let at = match tls.iter().position(|(e, _)| e == endpoint) {
        Some(at) => at,
        None => {
            tls.push((endpoint.to_owned(), Vec::new()));
            tls.len() - 1
        }
    };
    let files = &mut tls[at].1;
    match files.iter_mut().find(|(f, _)| f == file) {
        Some(slot) => slot.1 = data,
        None => files.push((file.to_owned(), data)),
    }
    Ok(())
}

/// `store.Import`'s reading: a zip archive when its first bytes are a zip
/// file's, else tar. Docker writes the metadata as soon as it reads it
/// and fails later on a bad entry, leaving the context half imported;
/// here a failure writes nothing.
pub fn read_import(source: impl Read) -> Result<Imported, String> {
    let mut limited = Limited { inner: source, left: IMPORT_LIMIT as i64 };
    let mut head = Vec::new();
    (&mut limited).take(512).read_to_end(&mut head).map_err(|e| e.to_string())?;
    if head.starts_with(b"PK\x03\x04") {
        let mut body = head;
        limited.read_to_end(&mut body).map_err(|e| e.to_string())?;
        return read_zip(&body);
    }
    read_tar(io::Cursor::new(head).chain(limited))
}

fn read_tar(source: impl Read) -> Result<Imported, String> {
    let mut reader = tar::Reader::new(source);
    let mut meta = None;
    let mut tls = Vec::new();
    while let Some(header) = reader.next().map_err(|e| e.to_string())? {
        if header.kind != tar::Kind::Regular {
            continue;
        }
        let name = String::from_utf8_lossy(&header.name).into_owned();
        check_path(&name)?;
        let mut data = Vec::new();
        reader.read_to_end(&mut data).map_err(|e| e.to_string())?;
        if name == "meta.json" {
            meta = Some(parse_import_meta(&data)?);
        } else {
            add_tls(&mut tls, &name, data)?;
        }
    }
    let meta = meta.ok_or("invalid context: no metadata found")?;
    Ok(Imported { meta, tls })
}

/// `parseMetadata`: `json.Unmarshal` into the untyped `store.Metadata`.
fn parse_import_meta(data: &[u8]) -> Result<Value, String> {
    let value = parse_json(data).map_err(|e| e.0)?;
    let entries = match &value {
        Value::Map(entries) => entries,
        Value::Nil => return Ok(Value::Map(Vec::new())),
        other => return Err(type_error(other, "Go value of type store.Metadata")),
    };
    for (key, v) in entries {
        if key.eq_ignore_ascii_case("Name") && !matches!(v, Value::Str(_) | Value::Nil) {
            return Err(type_error(v, "Go struct field Metadata.Name of type string"));
        }
        if key.eq_ignore_ascii_case("Endpoints") && !matches!(v, Value::Map(_) | Value::Nil) {
            return Err(type_error(v, "Go struct field Metadata.Endpoints of type map[string]interface {}"));
        }
    }
    Ok(value)
}

/// The `meta.json` `CreateOrUpdate` writes for an imported context named
/// `name`: `json.Marshal` of the untyped `store.Metadata`.
pub fn imported_json(meta: &Value, name: &str) -> String {
    let entries = match meta {
        Value::Map(entries) => entries.as_slice(),
        _ => &[],
    };
    let mut out = String::from("{\"Name\":");
    json_string(&mut out, name, true);
    if let Some(metadata) = field(entries, "Metadata").filter(|m| !matches!(m, Value::Nil)) {
        out.push_str(",\"Metadata\":");
        out.push_str(&metadata.marshal_any());
    }
    if let Some(Value::Map(endpoints)) = field(entries, "Endpoints")
        && !endpoints.is_empty()
    {
        out.push_str(",\"Endpoints\":");
        out.push_str(&Value::Map(endpoints.clone()).marshal_any());
    }
    out.push('}');
    out
}

/// The Docker endpoint's host an imported context names, when it names
/// one as a string.
pub fn imported_host(meta: &Value) -> Option<String> {
    let Value::Map(entries) = meta else { return None };
    let Some(Value::Map(endpoints)) = field(entries, "Endpoints") else { return None };
    let Some(Value::Map(docker)) = endpoints.iter().find(|(k, _)| k == DOCKER_ENDPOINT).map(|(_, v)| v) else { return None };
    match field(docker, "Host") {
        Some(Value::Str(host)) => Some(host.clone()),
        _ => None,
    }
}

fn u16_at(b: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn u32_at(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as usize
}

/// `archive/zip`'s reader over the whole body, for the entries that are
/// regular files. Zip64 archives are not read.
fn read_zip(body: &[u8]) -> Result<Imported, String> {
    const NOT_ZIP: &str = "zip: not a valid zip file";
    let search_from = body.len().saturating_sub(22 + 65535);
    let end = (search_from..body.len().saturating_sub(21)).rev().find(|&i| body[i..].starts_with(b"PK\x05\x06")).ok_or(NOT_ZIP)?;
    let count = u16_at(body, end + 10);
    let mut at = u32_at(body, end + 16);
    let mut meta = None;
    let mut tls = Vec::new();
    for _ in 0..count {
        if at + 46 > body.len() || !body[at..].starts_with(b"PK\x01\x02") {
            return Err(NOT_ZIP.to_owned());
        }
        let made_by = body[at + 5];
        let method = u16_at(body, at + 10);
        let crc = u32_at(body, at + 16) as u32;
        let compressed = u32_at(body, at + 20);
        let name_len = u16_at(body, at + 28);
        let extra_len = u16_at(body, at + 30);
        let comment_len = u16_at(body, at + 32);
        let external = u32_at(body, at + 38) as u32;
        let local = u32_at(body, at + 42);
        let name_end = at + 46 + name_len;
        if name_end > body.len() {
            return Err(NOT_ZIP.to_owned());
        }
        let name = String::from_utf8_lossy(&body[at + 46..name_end]).into_owned();
        at = name_end + extra_len + comment_len;
        let mode_type = match made_by {
            3 | 19 => (external >> 16) & 0o170_000,
            _ if external & 0x10 != 0 => 0o040_000,
            _ => 0,
        };
        if name.ends_with('/') || (mode_type != 0 && mode_type != 0o100_000) {
            continue;
        }
        check_path(&name)?;
        if local + 30 > body.len() || !body[local..].starts_with(b"PK\x03\x04") {
            return Err(NOT_ZIP.to_owned());
        }
        let data_at = local + 30 + u16_at(body, local + 26) + u16_at(body, local + 28);
        let raw = body.get(data_at..data_at + compressed).ok_or("unexpected EOF")?;
        let data = match method {
            0 => raw.to_vec(),
            8 => {
                let mut out = Vec::new();
                flate2::read::DeflateDecoder::new(raw).take(IMPORT_LIMIT as u64 + 1).read_to_end(&mut out).map_err(|e| e.to_string())?;
                if out.len() > IMPORT_LIMIT && name == "meta.json" {
                    return Err("read exceeds the defined limit".to_owned());
                }
                out
            }
            _ => return Err("zip: unsupported compression algorithm".to_owned()),
        };
        let mut sum = flate2::Crc::new();
        sum.update(&data);
        if sum.sum() != crc {
            return Err("zip: checksum error".to_owned());
        }
        if name == "meta.json" {
            meta = Some(parse_import_meta(&data)?);
        } else {
            add_tls(&mut tls, &name, data)?;
        }
    }
    let meta = meta.ok_or("invalid context: no metadata found")?;
    Ok(Imported { meta, tls })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_metadata_reads_with_dockers_types_and_errors() {
        let meta = parse_stored(br#"{"Name":"c7","Metadata":{"Z":1.50,"Description":"d <x>"},"Endpoints":{"docker":{"host":"unix:///a.sock"},"other":{"b":2,"a":1}}}"#).unwrap();
        assert_eq!(meta.docker().unwrap().host, "unix:///a.sock", "field names match regardless of case");
        assert_eq!(meta.description(), "d <x>");
        assert_eq!(meta.to_json(), r#"{"Name":"c7","Metadata":{"Description":"d \u003cx\u003e","Z":1.5},"Endpoints":{"docker":{"Host":"unix:///a.sock","SkipTLSVerify":false},"other":{"a":1,"b":2}}}"#);
        for (doc, error) in [
            (&br#"[1]"#[..], "json: cannot unmarshal array into Go value of type store.untypedContextMetadata"),
            (br#"{"Name":1}"#, "json: cannot unmarshal number into Go struct field untypedContextMetadata.Name of type string"),
            (br#"{"Endpoints":"x"}"#, "json: cannot unmarshal string into Go struct field untypedContextMetadata.Endpoints of type map[string]jsontext.Value"),
            (br#"{"Metadata":[1]}"#, "json: cannot unmarshal array into Go value of type map[string]interface {}"),
            (br#"{"Endpoints":{"docker":[1]}}"#, "json: cannot unmarshal array into Go value of type context.EndpointMetaBase"),
            (br#"{"Endpoints":{"docker":{"Host":1}}}"#, "json: cannot unmarshal number into Go struct field EndpointMetaBase.Host of type string"),
            (br#"{"Endpoints":{"docker":{"SkipTLSVerify":"x"}}}"#, "json: cannot unmarshal string into Go struct field EndpointMetaBase.SkipTLSVerify of type bool"),
            (b"", "unexpected end of JSON input"),
        ] {
            assert_eq!(parse_stored(doc).unwrap_err(), error, "{}", String::from_utf8_lossy(doc));
        }
        assert_eq!(parse_stored(br#"{"Endpoints":{"docker":null}}"#).unwrap().docker().unwrap_err(), "endpoint \"docker\" is not of type EndpointMeta");
        assert_eq!(parse_stored(b"null").unwrap().docker().unwrap_err(), "cannot find docker endpoint in context");
    }

    #[test]
    fn import_paths_and_names_follow_docker() {
        assert_eq!(clean("tls/../x"), "x");
        assert_eq!(clean("tls//a"), "tls/a");
        assert!(check_path("tls/docker/ca.pem").is_ok());
        assert_eq!(check_path("etc/passwd").unwrap_err(), "etc/passwd: unexpected context file");
        assert_eq!(check_path("tls/../x").unwrap_err(), "tls/../x: unexpected path format");
        let mut tls = Vec::new();
        assert_eq!(add_tls(&mut tls, "tls/ca.pem", Vec::new()).unwrap_err(), "archive format is invalid");
        assert_eq!(validate_name("-bad").unwrap_err(), "context name \"-bad\" is invalid, names are validated against regexp \"^[a-zA-Z0-9][a-zA-Z0-9_.+-]+$\"");
        let meta = parse_import_meta(br#"{"name":"orig","Metadata":"text","Endpoints":{"docker":{"Host":"unix:///i.sock","x":[1.0]}},"Extra":1}"#).unwrap();
        assert_eq!(imported_json(&meta, "c7i"), r#"{"Name":"c7i","Metadata":"text","Endpoints":{"docker":{"Host":"unix:///i.sock","x":[1]}}}"#);
        assert_eq!(imported_host(&meta).as_deref(), Some("unix:///i.sock"));
    }
}
