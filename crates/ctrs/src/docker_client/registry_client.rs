//! The registry client `manifest` uses: Docker CLI 29.10.0's
//! `internal/registryclient` and `internal/registry` endpoints over the
//! registry client of `docker/distribution` v2.8.3 (its ping, challenges,
//! token and basic authentication, manifest and blob requests, and error
//! decoding), with their error text; and the client-side login `login`
//! falls back to without an engine (`internal/registry` `Service.Auth`).
//! Requests go over the engine's HTTP(S) stack, `ctrs_image::http_client`,
//! one connection each, as Docker's transport disables keep-alives.

use std::io::Read;
use std::rc::Rc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use ctrs_image::http_client::HttpClient;
use ctrs_image::http_client::HttpRequest;
use ctrs_image::http_client::AnswerError;
use ctrs_image::http_client::HttpResponse;
use ctrs_image::http_client::Proxies;
use ctrs_image::http_client::SendError;
use ctrs_image::http_client::TlsSettings;
use ctrs_image::http_client::TlsVerification;
use sha2::Digest as _;

use super::auth;
use super::auth::AuthConfig;
use super::base64;
use super::base64::Alphabet;
use super::gotype;
use super::log;
use super::manifest::Descriptor;
use super::manifest::ImageManifest;
use super::manifest::Platform;
use super::opts;
use super::reference::Named;
use super::value;
use super::value::Value;
use super::Cli;

pub const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";

/// The media types distribution registers, the `Accept` of a manifest
/// request.
const MANIFEST_MEDIA_TYPES: [&str; 4] = [DOCKER_MANIFEST, DOCKER_LIST, OCI_MANIFEST, OCI_INDEX];

const DOCKER_HUB_V2: &str = "registry-1.docker.io";
/// `net.Dialer.Timeout` of Docker's registry transport; it also bounds the
/// TLS handshake here.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The ping's and the token request's `http.Client.Timeout`.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
/// Go's `http.Client` refuses the tenth redirect.
const MAX_REDIRECTS: usize = 9;
const MINIMUM_TOKEN_LIFETIME: u64 = 60;

/// The `errcode` descriptors distribution registers: value and message.
const ERROR_CODES: &[(&str, &str)] = &[
    ("UNKNOWN", "unknown error"),
    ("UNSUPPORTED", "The operation is unsupported."),
    ("UNAUTHORIZED", "authentication required"),
    ("DENIED", "requested access to the resource is denied"),
    ("UNAVAILABLE", "service unavailable"),
    ("TOOMANYREQUESTS", "too many requests"),
    ("DIGEST_INVALID", "provided digest did not match uploaded content"),
    ("SIZE_INVALID", "provided length did not match content length"),
    ("NAME_INVALID", "invalid repository name"),
    ("TAG_INVALID", "manifest tag did not match URI"),
    ("NAME_UNKNOWN", "repository name not known to registry"),
    ("MANIFEST_UNKNOWN", "manifest unknown"),
    ("MANIFEST_INVALID", "manifest invalid"),
    ("MANIFEST_UNVERIFIED", "manifest failed signature verification"),
    ("MANIFEST_BLOB_UNKNOWN", "blob unknown to registry"),
    ("BLOB_UNKNOWN", "blob unknown to registry"),
    ("BLOB_UPLOAD_UNKNOWN", "blob upload unknown to registry"),
    ("BLOB_UPLOAD_INVALID", "blob upload invalid"),
    ("PAGINATION_NUMBER_INVALID", "invalid number of results requested"),
];

/// `errcode.ParseErrorCode`: a registered value, else `UNKNOWN`.
fn error_code(value: &str) -> &'static str {
    ERROR_CODES.iter().find(|(v, _)| *v == value).map_or("UNKNOWN", |(v, _)| v)
}

fn code_message(code: &str) -> &'static str {
    ERROR_CODES.iter().find(|(v, _)| *v == code).map_or("unknown error", |(_, m)| m)
}

/// An error of distribution's client, typed where the code that receives
/// it decides by its type.
#[derive(Debug)]
pub enum RegistryError {
    /// `errcode.Errors`.
    Errors(Vec<RegistryError>),
    /// `errcode.ErrorCode`: a decoded error with no detail whose message
    /// was empty or the code's own.
    Code(&'static str),
    /// `errcode.Error`.
    Error { code: &'static str, message: String },
    /// `*client.UnexpectedHTTPResponseError`.
    UnexpectedResponse { status: u16, cause: String, body: Vec<u8> },
    /// `*client.UnexpectedHTTPStatusError`, with Go's `resp.Status`.
    UnexpectedStatus(String),
    /// Any other error, in Go's words.
    Other(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code_text = |code: &str| code.to_lowercase().replace('_', " ");
        match self {
            RegistryError::Errors(list) => match list.as_slice() {
                [] => f.write_str("<nil>"),
                [one] => one.fmt(f),
                many => {
                    f.write_str("errors:\n")?;
                    for e in many {
                        writeln!(f, "{e}")?;
                    }
                    Ok(())
                }
            },
            RegistryError::Code(code) => f.write_str(&code_text(code)),
            RegistryError::Error { code, message } => write!(f, "{}: {message}", code_text(code)),
            RegistryError::UnexpectedResponse { status, cause, body } => write!(f, "error parsing HTTP {status} response body: {cause}: {}", opts::go_quote(&String::from_utf8_lossy(body))),
            RegistryError::UnexpectedStatus(status) => write!(f, "received unexpected HTTP status: {status}"),
            RegistryError::Other(text) => f.write_str(text),
        }
    }
}

impl RegistryError {
    /// `continueOnError`: whether `iterateEndpoints` tries the next
    /// endpoint after this error.
    fn continues(&self) -> bool {
        match self {
            RegistryError::Errors(list) => list.first().is_none_or(RegistryError::continues),
            RegistryError::Error { code, .. } => matches!(*code, "UNAUTHORIZED" | "MANIFEST_UNKNOWN" | "NAME_UNKNOWN"),
            RegistryError::UnexpectedResponse { .. } => true,
            RegistryError::Code(_) | RegistryError::UnexpectedStatus(_) | RegistryError::Other(_) => false,
        }
    }
}

impl From<String> for RegistryError {
    fn from(text: String) -> Self {
        RegistryError::Other(text)
    }
}

/// `distribution.Descriptor` as a manifest names a blob.
#[derive(Clone, Debug, Default)]
pub struct BlobRef {
    pub media_type: String,
    pub size: i64,
    pub digest: String,
    pub urls: Vec<String>,
    pub annotations: Vec<(String, String)>,
    pub has_platform: bool,
}

/// `schema2.DeserializedManifest` or `ocischema.DeserializedManifest`.
#[derive(Clone, Debug, Default)]
pub struct ImageDoc {
    /// The bytes it was decoded from, which it encodes and hashes as.
    pub canonical: Vec<u8>,
    pub schema_version: i64,
    pub media_type: String,
    pub config: BlobRef,
    pub layers: Vec<BlobRef>,
    /// The OCI manifest's own annotations.
    pub annotations: Vec<(String, String)>,
}

impl ImageDoc {
    /// `References`: the config, then the layers.
    pub fn references(&self) -> Vec<String> {
        std::iter::once(&self.config).chain(&self.layers).map(|d| d.digest.clone()).collect()
    }
}

/// `manifestlist.PlatformSpec`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformSpec {
    pub architecture: String,
    pub os: String,
    pub os_version: String,
    pub os_features: Vec<String>,
    pub variant: String,
    pub features: Vec<String>,
}

/// `manifestlist.ManifestDescriptor`.
#[derive(Clone, Debug, Default)]
pub struct ListEntry {
    pub media_type: String,
    pub size: i64,
    pub digest: String,
    pub urls: Vec<String>,
    pub annotations: Vec<(String, String)>,
    pub platform: PlatformSpec,
}

/// `manifestlist.DeserializedManifestList`, for a Docker list or an OCI
/// index.
#[derive(Clone, Debug, Default)]
pub struct ListDoc {
    pub canonical: Vec<u8>,
    pub schema_version: i64,
    pub media_type: String,
    pub manifests: Vec<ListEntry>,
}

impl ListDoc {
    /// `manifestlist.FromDescriptors`: an OCI index when the first entry is
    /// an OCI manifest, else a Docker list, encoded with 3-space indents.
    pub fn from_entries(entries: Vec<ListEntry>) -> ListDoc {
        let media_type = if entries.first().is_some_and(|e| e.media_type == OCI_MANIFEST) { OCI_INDEX } else { DOCKER_LIST };
        let mut out = String::new();
        out.push_str("{\"schemaVersion\":2,\"mediaType\":");
        value::json_string(&mut out, media_type, true);
        out.push_str(",\"manifests\":[");
        for (i, e) in entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('{');
            let mut fields: Vec<String> = Vec::new();
            if !e.media_type.is_empty() {
                fields.push(format!("\"mediaType\":{}", json_text(&e.media_type)));
            }
            if e.size != 0 {
                fields.push(format!("\"size\":{}", e.size));
            }
            if !e.digest.is_empty() {
                fields.push(format!("\"digest\":{}", json_text(&e.digest)));
            }
            if !e.urls.is_empty() {
                fields.push(format!("\"urls\":{}", json_strings(&e.urls)));
            }
            if !e.annotations.is_empty() {
                fields.push(format!("\"annotations\":{}", json_map(&e.annotations)));
            }
            fields.push(format!("\"platform\":{}", platform_spec_json(&e.platform)));
            out.push_str(&fields.join(","));
            out.push('}');
        }
        out.push_str("]}");
        ListDoc { canonical: value::indent(out.as_bytes(), "   "), schema_version: 2, media_type: media_type.to_owned(), manifests: entries }
    }

    /// `Payload`'s media type.
    pub fn payload_media_type(&self) -> &str {
        if self.media_type.is_empty() { OCI_INDEX } else { &self.media_type }
    }
}

/// A manifest distribution decoded.
#[derive(Debug)]
pub enum Manifest {
    Schema2(ImageDoc),
    Oci(ImageDoc),
    List(ListDoc),
}

/// `distribution.UnmarshalManifest`: the schema registered for the
/// `Content-Type`'s media type.
pub fn unmarshal_manifest(content_type: &str, body: &[u8]) -> Result<Manifest, String> {
    let media_type = if content_type.is_empty() { String::new() } else { parse_media_type(content_type)? };
    match media_type.as_str() {
        DOCKER_MANIFEST => schema2_from_json(body).map(Manifest::Schema2),
        OCI_MANIFEST => {
            let doc = unmarshal(body)?;
            if member(&doc, "manifests").is_some_and(|v| !matches!(v, Value::Nil)) {
                return Err("ocimanifest: expected manifest but found index".to_owned());
            }
            oci_from_json(body).map(Manifest::Oci)
        }
        DOCKER_LIST => {
            let list = list_from_json(body)?;
            if list.media_type != DOCKER_LIST {
                return Err(format!("mediaType in manifest list should be '{DOCKER_LIST}' not '{}'", list.media_type));
            }
            Ok(Manifest::List(list))
        }
        OCI_INDEX => {
            let doc = unmarshal(body)?;
            if member(&doc, "config").is_some_and(|v| !matches!(v, Value::Nil)) || member(&doc, "layers").is_some_and(|v| !matches!(v, Value::Nil)) {
                return Err("index: expected index but found manifest".to_owned());
            }
            let list = list_from_json(body)?;
            if !list.media_type.is_empty() && list.media_type != OCI_INDEX {
                return Err(format!("if present, mediaType in image index should be '{OCI_INDEX}' not '{}'", list.media_type));
            }
            Ok(Manifest::List(list))
        }
        other => Err(format!("unsupported manifest media type and no default available: {other}")),
    }
}

/// `schema2.DeserializedManifest.UnmarshalJSON`.
pub fn schema2_from_json(body: &[u8]) -> Result<ImageDoc, String> {
    let doc = image_doc(body, "schema2.Manifest")?;
    if doc.media_type != DOCKER_MANIFEST {
        return Err(format!("mediaType in manifest should be '{DOCKER_MANIFEST}' not '{}'", doc.media_type));
    }
    Ok(doc)
}

/// `ocischema.DeserializedManifest.UnmarshalJSON`.
pub fn oci_from_json(body: &[u8]) -> Result<ImageDoc, String> {
    let doc = image_doc(body, "ocischema.Manifest")?;
    if !doc.media_type.is_empty() && doc.media_type != OCI_MANIFEST {
        return Err(format!("if present, mediaType in manifest should be '{OCI_MANIFEST}' not '{}'", doc.media_type));
    }
    Ok(doc)
}

fn image_doc(body: &[u8], type_name: &str) -> Result<ImageDoc, String> {
    let doc = unmarshal(body)?;
    let g = GoDecoder::new(type_name);
    let entries = g.object(&doc)?;
    let mut out = ImageDoc { canonical: body.to_vec(), ..ImageDoc::default() };
    for (key, v) in entries {
        if folds(key, "schemaVersion") {
            out.schema_version = g.int(v, "schemaVersion", "int", out.schema_version)?;
        } else if folds(key, "mediaType") {
            out.media_type = g.string(v, "mediaType", &out.media_type)?;
        } else if folds(key, "config") {
            out.config = g.blob(v, "config", "distribution.Descriptor", out.config.clone())?;
        } else if folds(key, "layers") {
            out.layers = g.list(v, "layers", "[]distribution.Descriptor", |g, item, path| g.blob(item, path, "distribution.Descriptor", BlobRef::default()))?;
        } else if type_name == "ocischema.Manifest" && folds(key, "annotations") {
            out.annotations = g.string_map(v, "annotations")?;
        }
    }
    Ok(out)
}

fn list_from_json(body: &[u8]) -> Result<ListDoc, String> {
    let doc = unmarshal(body)?;
    let g = GoDecoder::new("manifestlist.ManifestList");
    let entries = g.object(&doc)?;
    let mut out = ListDoc { canonical: body.to_vec(), ..ListDoc::default() };
    for (key, v) in entries {
        if folds(key, "schemaVersion") {
            out.schema_version = g.int(v, "schemaVersion", "int", out.schema_version)?;
        } else if folds(key, "mediaType") {
            out.media_type = g.string(v, "mediaType", &out.media_type)?;
        } else if folds(key, "manifests") {
            out.manifests = g.list(v, "manifests", "[]manifestlist.ManifestDescriptor", |g, item, path| g.list_entry(item, path))?;
        }
    }
    Ok(out)
}

/// `json.Unmarshal`'s syntax check of a whole document, then every member
/// of every object in order, as a struct decode sees them.
pub(super) fn unmarshal(body: &[u8]) -> Result<Value, String> {
    value::parse_json(body).map_err(|e| e.0)?;
    value::decode_members(body).map(|(v, _)| v).map_err(|e| e.text())
}

pub(super) fn folds(key: &str, name: &str) -> bool {
    key == name || value::json_name_folds(key, name)
}

/// The last member of an object that decodes into the field `name`.
fn member<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    match doc {
        Value::Map(entries) => entries.iter().rev().find(|(k, _)| folds(k, name)).map(|(_, v)| v),
        _ => None,
    }
}

/// Decodes members into Go struct fields with Go 1.27's type errors.
pub(super) struct GoDecoder {
    type_name: String,
}

impl GoDecoder {
    pub(super) fn new(type_name: &str) -> GoDecoder {
        GoDecoder { type_name: type_name.to_owned() }
    }

    pub(super) fn field(&self, path: &str) -> String {
        let short = self.type_name.rsplit('.').next().unwrap_or(&self.type_name);
        format!("{short}.{path}")
    }

    pub(super) fn mismatch(&self, v: &Value, path: &str, go_type: &str) -> String {
        format!("json: cannot unmarshal {} into Go struct field {} of type {go_type}", kind(v), self.field(path))
    }

    pub(super) fn object<'v>(&self, v: &'v Value) -> Result<&'v [(String, Value)], String> {
        match v {
            Value::Map(entries) => Ok(entries),
            Value::Nil => Ok(&[]),
            other => Err(format!("json: cannot unmarshal {} into Go value of type {}", kind(other), self.type_name)),
        }
    }

    pub(super) fn string(&self, v: &Value, path: &str, current: &str) -> Result<String, String> {
        match v {
            Value::Str(s) => Ok(s.clone()),
            Value::Nil => Ok(current.to_owned()),
            other => Err(self.mismatch(other, path, "string")),
        }
    }

    pub(super) fn int(&self, v: &Value, path: &str, go_type: &str, current: i64) -> Result<i64, String> {
        match v {
            Value::Number(text) => text.parse::<i64>().map_err(|_| format!("json: cannot unmarshal number {text} into Go struct field {} of type {go_type}", self.field(path))),
            Value::Nil => Ok(current),
            other => Err(self.mismatch(other, path, go_type)),
        }
    }

    pub(super) fn strings(&self, v: &Value, path: &str) -> Result<Vec<String>, String> {
        self.list(v, path, "[]string", |g, item, p| g.string(item, p, ""))
    }

    pub(super) fn string_map(&self, v: &Value, path: &str) -> Result<Vec<(String, String)>, String> {
        match v {
            Value::Map(entries) => {
                let mut out: Vec<(String, String)> = Vec::new();
                for (k, item) in entries {
                    let text = self.string(item, &format!("{path}.{k}"), "")?;
                    match out.iter_mut().find(|(o, _)| o == k) {
                        Some(slot) => slot.1 = text,
                        None => out.push((k.clone(), text)),
                    }
                }
                Ok(out)
            }
            Value::Nil => Ok(Vec::new()),
            other => Err(self.mismatch(other, path, "map[string]string")),
        }
    }

    fn list<T>(&self, v: &Value, path: &str, go_type: &str, mut item: impl FnMut(&GoDecoder, &Value, &str) -> Result<T, String>) -> Result<Vec<T>, String> {
        match v {
            Value::List(items) => items.iter().enumerate().map(|(i, x)| item(self, x, &format!("{path}.{i}"))).collect(),
            Value::Nil => Ok(Vec::new()),
            other => Err(self.mismatch(other, path, go_type)),
        }
    }

    fn blob(&self, v: &Value, path: &str, go_type: &str, mut out: BlobRef) -> Result<BlobRef, String> {
        let entries = match v {
            Value::Map(entries) => entries,
            Value::Nil => return Ok(out),
            other => return Err(self.mismatch(other, path, go_type)),
        };
        for (key, x) in entries {
            if folds(key, "mediaType") {
                out.media_type = self.string(x, &format!("{path}.mediaType"), &out.media_type)?;
            } else if folds(key, "size") {
                out.size = self.int(x, &format!("{path}.size"), "int64", out.size)?;
            } else if folds(key, "digest") {
                out.digest = self.string(x, &format!("{path}.digest"), &out.digest)?;
            } else if folds(key, "urls") {
                out.urls = self.strings(x, &format!("{path}.urls"))?;
            } else if folds(key, "annotations") {
                out.annotations = self.string_map(x, &format!("{path}.annotations"))?;
            } else if folds(key, "platform") {
                out.has_platform = match x {
                    Value::Map(_) => {
                        self.platform(x, &format!("{path}.platform"), Platform::default())?;
                        true
                    }
                    Value::Nil => false,
                    other => return Err(self.mismatch(other, &format!("{path}.platform"), "v1.Platform")),
                };
            }
        }
        Ok(out)
    }

    fn list_entry(&self, v: &Value, path: &str) -> Result<ListEntry, String> {
        let entries = match v {
            Value::Map(entries) => entries,
            Value::Nil => return Ok(ListEntry::default()),
            other => return Err(self.mismatch(other, path, "manifestlist.ManifestDescriptor")),
        };
        let mut out = ListEntry::default();
        for (key, x) in entries {
            if folds(key, "mediaType") {
                out.media_type = self.string(x, &format!("{path}.mediaType"), &out.media_type)?;
            } else if folds(key, "size") {
                out.size = self.int(x, &format!("{path}.size"), "int64", out.size)?;
            } else if folds(key, "digest") {
                out.digest = self.string(x, &format!("{path}.digest"), &out.digest)?;
            } else if folds(key, "urls") {
                out.urls = self.strings(x, &format!("{path}.urls"))?;
            } else if folds(key, "annotations") {
                out.annotations = self.string_map(x, &format!("{path}.annotations"))?;
            } else if folds(key, "platform") {
                out.platform = self.platform_spec(x, &format!("{path}.platform"), out.platform.clone())?;
            }
        }
        Ok(out)
    }

    pub(super) fn platform_spec(&self, v: &Value, path: &str, mut out: PlatformSpec) -> Result<PlatformSpec, String> {
        let entries = match v {
            Value::Map(entries) => entries,
            Value::Nil => return Ok(out),
            other => return Err(self.mismatch(other, path, "manifestlist.PlatformSpec")),
        };
        for (key, x) in entries {
            if folds(key, "architecture") {
                out.architecture = self.string(x, &format!("{path}.architecture"), &out.architecture)?;
            } else if folds(key, "os") {
                out.os = self.string(x, &format!("{path}.os"), &out.os)?;
            } else if folds(key, "os.version") {
                out.os_version = self.string(x, &format!("{path}.os.version"), &out.os_version)?;
            } else if folds(key, "os.features") {
                out.os_features = self.strings(x, &format!("{path}.os.features"))?;
            } else if folds(key, "variant") {
                out.variant = self.string(x, &format!("{path}.variant"), &out.variant)?;
            } else if folds(key, "features") {
                out.features = self.strings(x, &format!("{path}.features"))?;
            }
        }
        Ok(out)
    }

    /// `v1.Platform`'s fields decoded over `out`.
    pub(super) fn platform(&self, v: &Value, path: &str, mut out: Platform) -> Result<Platform, String> {
        let entries = match v {
            Value::Map(entries) => entries,
            Value::Nil => return Ok(out),
            other => return Err(self.mismatch(other, path, "v1.Platform")),
        };
        let at = |name: &str| if path.is_empty() { name.to_owned() } else { format!("{path}.{name}") };
        for (key, x) in entries {
            if folds(key, "architecture") {
                out.architecture = self.string(x, &at("architecture"), &out.architecture)?;
            } else if folds(key, "os") {
                out.os = self.string(x, &at("os"), &out.os)?;
            } else if folds(key, "os.version") {
                out.os_version = self.string(x, &at("os.version"), &out.os_version)?;
            } else if folds(key, "os.features") {
                out.os_features = self.strings(x, &at("os.features"))?;
            } else if folds(key, "variant") {
                out.variant = self.string(x, &at("variant"), &out.variant)?;
            }
        }
        Ok(out)
    }
}

/// How Go names a JSON value's kind in a type error.
pub(super) fn kind(v: &Value) -> &'static str {
    match v {
        Value::Str(_) => "string",
        Value::Number(_) | Value::Int(_) | Value::Float(_) => "number",
        Value::Bool(_) => "bool",
        Value::List(_) | Value::NilSlice => "array",
        Value::Map(_) | Value::NilMap | Value::Object(_) => "object",
        Value::Nil | Value::Unset | Value::Go(_) => "null",
    }
}

/// `v1.Platform` decoded from an image config, as `pullManifestSchemaV2`
/// fills a descriptor's platform from it.
fn platform_from_config(config: &[u8]) -> Result<Platform, String> {
    let doc = unmarshal(config)?;
    let g = GoDecoder::new("v1.Platform");
    g.object(&doc)?;
    g.platform(&doc, "", Platform::default())
}

/// `mime.ParseMediaType`'s media type: lower case, parameters dropped.
fn parse_media_type(header: &str) -> Result<String, String> {
    let base = header.split(';').next().unwrap_or("").trim();
    if base.is_empty() {
        return Err("mime: no media type".to_owned());
    }
    let is_token = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?=".contains(&b));
    match base.split_once('/') {
        Some((kind, sub)) if is_token(kind) && is_token(sub) => Ok(base.to_ascii_lowercase()),
        Some((kind, _)) if !is_token(kind) => Err("mime: expected token after slash".to_owned()),
        Some(_) => Err("mime: expected token after slash".to_owned()),
        None => Err("mime: expected slash after first token".to_owned()),
    }
}

fn json_text(s: &str) -> String {
    let mut out = String::new();
    value::json_string(&mut out, s, true);
    out
}

fn json_strings(list: &[String]) -> String {
    format!("[{}]", list.iter().map(|s| json_text(s)).collect::<Vec<_>>().join(","))
}

/// A `map[string]string` as `encoding/json` writes it: keys sorted.
pub fn json_map(entries: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    format!("{{{}}}", sorted.iter().map(|(k, v)| format!("{}:{}", json_text(k), json_text(v))).collect::<Vec<_>>().join(","))
}

fn platform_spec_json(p: &PlatformSpec) -> String {
    let mut fields = vec![format!("\"architecture\":{}", json_text(&p.architecture)), format!("\"os\":{}", json_text(&p.os))];
    if !p.os_version.is_empty() {
        fields.push(format!("\"os.version\":{}", json_text(&p.os_version)));
    }
    if !p.os_features.is_empty() {
        fields.push(format!("\"os.features\":{}", json_strings(&p.os_features)));
    }
    if !p.variant.is_empty() {
        fields.push(format!("\"variant\":{}", json_text(&p.variant)));
    }
    if !p.features.is_empty() {
        fields.push(format!("\"features\":{}", json_strings(&p.features)));
    }
    format!("{{{}}}", fields.join(","))
}

/// `%v` of a decoded single-image manifest, as `fetchList` prints one it
/// did not expect.
fn go_print(manifest: &Manifest) -> String {
    let blob = |b: &BlobRef| format!("{{{} {} {} {} {} {}}}", b.media_type, b.size, b.digest, go_list(&b.urls), go_map(&b.annotations), if b.has_platform { "0xc000010000" } else { "<nil>" });
    let image = |doc: &ImageDoc, annotations: Option<&[(String, String)]>| {
        let layers = doc.layers.iter().map(blob).collect::<Vec<_>>().join(" ");
        let extra = annotations.map(|a| format!(" {}", go_map(a))).unwrap_or_default();
        let bytes = doc.canonical.iter().map(u8::to_string).collect::<Vec<_>>().join(" ");
        format!("&{{{{{{{} {}}} {} [{layers}]{extra}}} [{bytes}]}}", doc.schema_version, doc.media_type, blob(&doc.config))
    };
    match manifest {
        Manifest::Schema2(doc) => image(doc, None),
        Manifest::Oci(doc) => image(doc, Some(&doc.annotations)),
        Manifest::List(_) => "*manifestlist.DeserializedManifestList".to_owned(),
    }
}

fn go_list(items: &[String]) -> String {
    format!("[{}]", items.join(" "))
}

fn go_map(entries: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    format!("map[{}]", sorted.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>().join(" "))
}

/// `digest.FromBytes`: sha256.
pub fn digest_of(bytes: &[u8]) -> String {
    format!("sha256:{}", sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// `bytes` hashed with `digest`'s algorithm (`Algorithm().FromBytes`),
/// sha256 for an algorithm go-digest does not have.
pub(super) fn digest_with(digest: &str, bytes: &[u8]) -> String {
    let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    match digest.split_once(':').map(|(a, _)| a) {
        Some("sha384") => format!("sha384:{}", hex(&sha2::Sha384::digest(bytes))),
        Some("sha512") => format!("sha512:{}", hex(&sha2::Sha512::digest(bytes))),
        _ => digest_of(bytes),
    }
}

/// Whether `bytes` hash to `digest`, as `digest.Verifier` checks.
fn verifies(digest: &str, bytes: &[u8]) -> bool {
    digest_with(digest, bytes) == digest
}

/// `digest.Digest.Validate` of go-digest v1.0.0.
pub fn validate_digest(digest: &str) -> Result<(), String> {
    let Some(colon) = digest.find(':').filter(|&i| i > 0 && i + 1 < digest.len()) else { return Err("invalid checksum digest format".to_owned()) };
    let (algorithm, encoded) = (&digest[..colon], &digest[colon + 1..]);
    let size = match algorithm {
        "sha256" => 64,
        "sha384" => 96,
        "sha512" => 128,
        _ => return Err(if anchored_digest(digest) { "unsupported digest algorithm" } else { "invalid checksum digest format" }.to_owned()),
    };
    if encoded.len() != size {
        return Err("invalid checksum digest length".to_owned());
    }
    if !encoded.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("invalid checksum digest format".to_owned());
    }
    Ok(())
}

/// go-digest's `DigestRegexpAnchored`.
fn anchored_digest(digest: &str) -> bool {
    let Some((algorithm, encoded)) = digest.split_once(':') else { return false };
    let component_ok = |c: &str| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let algorithm_ok = !algorithm.is_empty() && algorithm.split(['+', '.', '_', '-']).all(component_ok);
    algorithm_ok && !encoded.is_empty() && encoded.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b'_' | b'-'))
}

/// `reference.WithDigest`'s check: distribution/reference's
/// `anchoredDigestRegexp`.
pub(super) fn reference_digest_ok(digest: &str) -> bool {
    let Some((algorithm, hex)) = digest.split_once(':') else { return false };
    let mut parts = algorithm.split(['-', '_', '+', '.']);
    let component_ok = |c: &str| c.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) && c.bytes().all(|b| b.is_ascii_alphanumeric());
    parts.all(component_ok) && hex.len() >= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A parsed `scheme://authority/path?query` URL.
#[derive(Clone, Debug)]
struct Url {
    scheme: String,
    authority: String,
    path: String,
    query: String,
}

impl Url {
    fn parse(text: &str) -> Option<Url> {
        let (scheme, rest) = text.split_once("://")?;
        let rest = rest.split('#').next().unwrap_or("");
        let (authority, tail) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
        Some(Url { scheme: scheme.to_ascii_lowercase(), authority: authority.to_owned(), path: path.to_owned(), query: query.to_owned() })
    }

    fn text(&self) -> String {
        let mut out = format!("{}://{}{}", self.scheme, self.authority, self.path);
        if !self.query.is_empty() {
            out.push('?');
            out.push_str(&self.query);
        }
        out
    }

    /// The host with its port, as `canonicalAddr` writes it.
    fn canonical_host(&self) -> String {
        let host = self.authority.rsplit('@').next().unwrap_or("").to_ascii_lowercase();
        let has_port = host.rfind(':').is_some_and(|c| host.rfind(']').is_none_or(|b| c > b));
        if has_port {
            return host;
        }
        let port = if self.scheme == "https" { "443" } else { "80" };
        format!("{host}:{port}")
    }

    /// `url.ResolveReference` of a redirect or upload `Location`.
    fn resolve(&self, location: &str) -> Url {
        if let Some(absolute) = Url::parse(location) {
            return absolute;
        }
        if let Some(rest) = location.strip_prefix("//") {
            return Url::parse(&format!("{}://{rest}", self.scheme)).unwrap_or_else(|| self.clone());
        }
        let location = location.split('#').next().unwrap_or("");
        let (path, query) = location.split_once('?').map_or((location, None), |(p, q)| (p, Some(q)));
        if path.is_empty() {
            return Url { query: query.map_or_else(|| self.query.clone(), str::to_owned), ..self.clone() };
        }
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            let dir = self.path.rfind('/').map_or("/", |i| &self.path[..=i]);
            format!("{dir}{path}")
        };
        Url { path, query: query.unwrap_or("").to_owned(), ..self.clone() }
    }

    /// `url.Values.Get` of a query parameter.
    fn query_value(&self, name: &str) -> Option<String> {
        parse_query(&self.query).into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query.split(['&']).filter(|p| !p.is_empty()).map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (unescape(k), unescape(v))
    }).collect()
}

fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match text.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(b) => {
                    out.push(b);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `url.QueryEscape`.
fn query_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `url.Values.Encode`: sorted by key, each key's values in order.
fn encode_query(pairs: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = pairs.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.iter().map(|(k, v)| format!("{}={}", query_escape(k), query_escape(v))).collect::<Vec<_>>().join("&")
}

/// `*url.Error`'s text.
fn url_error(method: &str, url: &str, cause: &str) -> String {
    let op: String = method.chars().take(1).chain(method.chars().skip(1).flat_map(char::to_lowercase)).collect();
    format!("{op} {}: {cause}", opts::go_quote(url))
}

/// The error Go's transport reports for a request that got no response.
fn send_error_text(error: &SendError, url: &Url) -> String {
    let authority = url.authority.rsplit('@').next().unwrap_or("");
    match error {
        SendError::ProxyConnect { host, port, cause } => format!("proxyconnect tcp: {}", dial_error_text(cause, host, &format!("{host}:{port}"))),
        SendError::ProxyRefused(reason) => reason.clone().unwrap_or_else(|| "unknown status code".to_owned()),
        SendError::ProxyAnswer(AnswerError::Truncated) => "unexpected EOF".to_owned(),
        SendError::ProxyAnswer(answer) => answer.to_string(),
        SendError::ProxyInCgi => "refusing to use HTTP_PROXY value in CGI environment; see golang.org/s/cgihttpproxy".to_owned(),
        other => {
            let name = match authority.rfind(':') {
                Some(c) if authority.rfind(']').is_none_or(|b| c > b) => &authority[..c],
                _ => authority,
            };
            dial_error_text(other, name.trim_start_matches('[').trim_end_matches(']'), &url.canonical_host())
        }
    }
}

/// `x509.HostnameError`'s text for a certificate whose SANs are `dns` and
/// `ips`: the IP addresses when `host` is one, else the DNS names.
fn hostname_error(host: &str, dns: &[String], ips: &[String]) -> String {
    if host.parse::<std::net::IpAddr>().is_ok() {
        if ips.is_empty() {
            return format!("x509: cannot validate certificate for {host} because it doesn't contain any IP SANs");
        }
        return format!("x509: certificate is valid for {}, not {host}", ips.join(", "));
    }
    if dns.is_empty() {
        return format!("x509: certificate is not valid for any names, but wanted to match {host}");
    }
    format!("x509: certificate is valid for {}, not {host}", dns.join(", "))
}

/// Go's `tls.alert` text for an alert code.
fn alert_text(code: u8) -> String {
    let text = match code {
        0 => "close notify",
        10 => "unexpected message",
        20 => "bad record MAC",
        21 => "decryption failed",
        22 => "record overflow",
        30 => "decompression failure",
        40 => "handshake failure",
        42 => "bad certificate",
        43 => "unsupported certificate",
        44 => "revoked certificate",
        45 => "expired certificate",
        46 => "unknown certificate",
        47 => "illegal parameter",
        48 => "unknown certificate authority",
        49 => "access denied",
        50 => "error decoding message",
        51 => "error decrypting message",
        60 => "export restriction",
        70 => "protocol version not supported",
        71 => "insufficient security level",
        80 => "internal error",
        86 => "inappropriate fallback",
        90 => "user canceled",
        100 => "no renegotiation",
        109 => "missing extension",
        110 => "unsupported extension",
        111 => "certificate unobtainable",
        112 => "unrecognized name",
        113 => "bad certificate status response",
        114 => "bad certificate hash value",
        115 => "unknown PSK identity",
        116 => "certificate required",
        120 => "no application protocol",
        121 => "encrypted client hello required",
        other => return format!("tls: alert({other})"),
    };
    format!("tls: {text}")
}

/// The DNS server a failed lookup names: on Linux, where Docker's static
/// build resolves names with Go's own resolver, the first `nameserver` of
/// `/etc/resolv.conf` that is an address, at port 53, else `127.0.0.1:53`;
/// none on macOS, where it asks the system's resolver.
pub fn name_server() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let conf = std::fs::read("/etc/resolv.conf").unwrap_or_default();
    let conf = String::from_utf8_lossy(&conf);
    let server = conf.lines().filter(|l| !l.starts_with([';', '#'])).find_map(|l| {
        let mut words = l.split_whitespace();
        (words.next() == Some("nameserver")).then(|| words.next()).flatten().filter(|a| a.parse::<std::net::IpAddr>().is_ok())
    });
    Some(match server {
        Some(a) if a.contains(':') => format!("[{a}]:53"),
        Some(a) => format!("{a}:53"),
        None => "127.0.0.1:53".to_owned(),
    })
}

/// Go's words for a connection to `address` (`host` as named) that failed.
fn dial_error_text(error: &SendError, host: &str, address: &str) -> String {
    match error {
        SendError::Connect(io) => {
            if io.to_string().contains("failed to lookup address information") {
                return match name_server() {
                    Some(server) => format!("dial tcp: lookup {host} on {server}: no such host"),
                    None => format!("dial tcp: lookup {host}: no such host"),
                };
            }
            let first = std::net::ToSocketAddrs::to_socket_addrs(address).ok().and_then(|mut a| a.next()).map_or_else(|| address.to_owned(), |a| a.to_string());
            format!("dial tcp {first}: connect: {}", super::errno_text(io))
        }
        SendError::Timeout => "context deadline exceeded (Client.Timeout exceeded while awaiting headers)".to_owned(),
        SendError::Other(text) => text.clone(),
        other => tls_text(other).unwrap_or_else(|| other.to_string()),
    }
}

/// Go's `crypto/tls` and `net/http` words for a TLS handshake or session
/// that failed; `None` for a failure that is not TLS's.
pub fn tls_text(error: &SendError) -> Option<String> {
    Some(match error {
        SendError::NotTls => "http: server gave HTTP response to HTTPS client".to_owned(),
        SendError::NotTlsRecord => "tls: first record does not look like a TLS handshake".to_owned(),
        SendError::UnknownAuthority => "tls: failed to verify certificate: x509: certificate signed by unknown authority".to_owned(),
        SendError::PlatformChainFailure(message) => format!("tls: failed to verify certificate: x509: {message}"),
        SendError::RemoteAlert(code) => format!("remote error: {}", alert_text(*code)),
        SendError::NameMismatch { host, dns, ips } => format!("tls: failed to verify certificate: {}", hostname_error(host, dns, ips)),
        SendError::LegacyCommonName => "tls: failed to verify certificate: x509: certificate relies on legacy Common Name field, use SANs instead".to_owned(),
        SendError::Validity { now, bound, expired } => {
            let at = |secs: u64, loc| super::gotime::Time::from_unix(i64::try_from(secs).unwrap_or(i64::MAX), loc).format("2006-01-02T15:04:05Z07:00");
            let relation = if *expired { "after" } else { "before" };
            format!("tls: failed to verify certificate: x509: certificate has expired or is not yet valid: current time {} is {relation} {}", at(*now, super::gotime::Loc::Local), at(*bound, super::gotime::Loc::Utc))
        }
        SendError::Eof => "EOF".to_owned(),
        SendError::Tls(text) => format!("tls: {text}"),
        _ => return None,
    })
}

fn read_all(mut response: HttpResponse) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    response.read_to_end(&mut body).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { "unexpected EOF".to_owned() } else { super::errno_text(&e) })?;
    Ok(body)
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    headers.push((name.to_owned(), value));
}

/// One `WWW-Authenticate` challenge.
#[derive(Clone, Debug)]
struct Challenge {
    scheme: String,
    params: Vec<(String, String)>,
}

impl Challenge {
    fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// `challenge.ResponseChallenges`: a 401's challenges.
fn response_challenges(response: &HttpResponse) -> Vec<Challenge> {
    if response.status != 401 {
        return Vec::new();
    }
    response.header_values("WWW-Authenticate").filter_map(parse_challenge).collect()
}

fn is_token(b: u8) -> bool {
    b > 31 && b < 127 && !b" \t\"(),/:;<=>?@[]\\{}".contains(&b)
}

fn token(s: &str) -> (&str, &str) {
    let end = s.bytes().position(|b| !is_token(b)).unwrap_or(s.len());
    (&s[..end], &s[end..])
}

fn skip_space(s: &str) -> &str {
    s.trim_start_matches([' ', '\t', '\r', '\n'])
}

/// `parseValueAndParams`.
fn parse_challenge(header: &str) -> Option<Challenge> {
    let (scheme, s) = token(header);
    if scheme.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    let mut rest = format!(",{}", skip_space(s));
    while let Some(after) = rest.strip_prefix(',') {
        let (key, after) = token(skip_space(after));
        if key.is_empty() {
            break;
        }
        let Some(after) = after.strip_prefix('=') else { break };
        let (value, after) = token_or_quoted(after);
        if value.is_empty() {
            break;
        }
        params.push((key.to_ascii_lowercase(), value));
        rest = skip_space(&after).to_owned();
    }
    Some(Challenge { scheme: scheme.to_ascii_lowercase(), params })
}

fn token_or_quoted(s: &str) -> (String, String) {
    let Some(quoted) = s.strip_prefix('"') else {
        let (t, rest) = token(s);
        return (t.to_owned(), rest.to_owned());
    };
    let mut out = String::new();
    let mut escaped = false;
    for (i, c) in quoted.char_indices() {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            return (out, quoted[i + 1..].to_owned());
        } else {
            out.push(c);
        }
    }
    (String::new(), String::new())
}

/// `client.HandleErrorResponse`.
fn handle_error_response(response: HttpResponse) -> RegistryError {
    let status = response.status;
    if !(400..500).contains(&status) {
        return RegistryError::UnexpectedStatus(format!("{status} {}", response.reason));
    }
    for c in response_challenges(&response) {
        if c.scheme != "bearer" {
            continue;
        }
        let code = match c.param("error") {
            Some("invalid_token") => "UNAUTHORIZED",
            Some("insufficient_scope") => "DENIED",
            _ => continue,
        };
        let message = c.param("error_description").filter(|d| !d.is_empty()).map_or_else(|| code_message(code).to_owned(), str::to_owned);
        let first = RegistryError::Error { code, message };
        let mut list = vec![first];
        match parse_error_response(response) {
            RegistryError::Errors(more) => list.extend(more),
            other => list.push(other),
        }
        return RegistryError::Errors(list);
    }
    let error = parse_error_response(response);
    if status == 401 && matches!(error, RegistryError::UnexpectedResponse { .. }) {
        return RegistryError::Error { code: "UNAUTHORIZED", message: code_message("UNAUTHORIZED").to_owned() };
    }
    error
}

/// `parseHTTPErrorResponse`.
fn parse_error_response(response: HttpResponse) -> RegistryError {
    let status = response.status;
    let content_type = response.header("Content-Type").unwrap_or("").to_owned();
    let body = match read_all(response) {
        Ok(body) => body,
        Err(e) => return RegistryError::Other(e),
    };
    let make = |details: String| {
        let code = match status {
            401 => "UNAUTHORIZED",
            403 => "DENIED",
            429 => "TOOMANYREQUESTS",
            _ => "UNKNOWN",
        };
        RegistryError::Error { code, message: details }
    };
    if content_type.is_empty() {
        return make(String::from_utf8_lossy(&body).into_owned());
    }
    match parse_media_type(&content_type) {
        Err(e) => return RegistryError::Other(format!("failed parsing content-type: {e}")),
        Ok(t) if t != "application/json" && t != "application/vnd.api+json" => return make(String::from_utf8_lossy(&body).into_owned()),
        Ok(_) => {}
    }
    if let Ok(Value::Map(entries)) = unmarshal(&body) {
        let members: Vec<&Value> = entries.iter().filter(|(k, _)| folds(k, "details")).map(|(_, v)| v).collect();
        let decodes = members.iter().all(|v| matches!(v, Value::Str(_) | Value::Nil));
        let details = members.iter().rev().find_map(|v| match v {
            Value::Str(text) => Some(text.clone()),
            _ => None,
        });
        if decodes && let Some(details) = details.filter(|d| !d.is_empty()) {
            return make(details);
        }
    }
    match decode_errors(&body) {
        Err(cause) => RegistryError::UnexpectedResponse { status, cause, body },
        Ok(list) if list.is_empty() => RegistryError::UnexpectedResponse { status, cause: "no error details found in HTTP response body".to_owned(), body },
        Ok(list) => RegistryError::Errors(list),
    }
}

/// `errcode.Errors.UnmarshalJSON`.
fn decode_errors(body: &[u8]) -> Result<Vec<RegistryError>, String> {
    let doc = unmarshal(body)?;
    let g = GoDecoder::new("struct { Errors []errcode.Error }");
    let entries = g.object(&doc)?;
    let mut list: Vec<RegistryError> = Vec::new();
    for (key, v) in entries {
        if !folds(key, "Errors") {
            continue;
        }
        list = g.list(v, "Errors", "[]errcode.Error", |g, item, path| {
            let fields = match item {
                Value::Map(fields) => fields.as_slice(),
                Value::Nil => &[],
                other => return Err(g.mismatch(other, path, "errcode.Error")),
            };
            let mut code = "UNKNOWN";
            let mut message = String::new();
            let mut detail = false;
            for (k, x) in fields {
                if folds(k, "code") {
                    code = match x {
                        Value::Str(s) => error_code(s),
                        Value::Nil => code,
                        other => return Err(g.mismatch(other, &format!("{path}.code"), "errcode.ErrorCode")),
                    };
                } else if folds(k, "message") {
                    message = g.string(x, &format!("{path}.message"), &message)?;
                } else if folds(k, "detail") {
                    detail = !matches!(x, Value::Nil);
                }
            }
            Ok(if !detail && (message.is_empty() || message == code_message(code)) { RegistryError::Code(code) } else { RegistryError::Error { code, message } })
        })?;
    }
    Ok(list)
}

/// How a request is authorized: `existingTokenHandler`, or the token and
/// basic handlers over the stored credentials.
#[derive(Debug)]
enum Handlers {
    RegistryToken(String),
    Credentials { auth: AuthConfig, scopes: Vec<String>, cached: Option<(String, SystemTime)>, client: TokenClient },
}

/// Whose token handler asks, which decides the options distribution's
/// `TokenHandlerOptions` get and what its credential store does with a
/// refresh token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenClient {
    /// `manifest`'s: distribution's default client ID, and a store that
    /// drops refresh tokens (`staticCredentialStore`).
    Manifest,
    /// The client-side login's: `OfflineAccess`, the client ID `docker`,
    /// and a store that keeps a refresh token as the identity token
    /// (`loginCredentialStore`).
    Login,
}

impl TokenClient {
    fn id(self) -> &'static str {
        match self {
            TokenClient::Manifest => "registry-client",
            TokenClient::Login => "docker",
        }
    }
}

/// `auth.NewAuthorizer`: the challenges the ping found, and the handlers.
#[derive(Debug)]
struct Authorizer {
    challenges: Vec<(String, Vec<Challenge>)>,
    handlers: Handlers,
}

impl Authorizer {
    fn authorize(&mut self, transport: &Transport, url: &Url, headers: &mut Vec<(String, String)>) -> Result<(), RegistryError> {
        let ping_path = match (url.path.find("/v2/"), url.path.find("/v1/")) {
            (Some(i), _) => url.path[..i + 4].to_owned(),
            (None, Some(i)) => format!("{}/v2/", &url.path[..i]),
            (None, None) => return Ok(()),
        };
        let key = format!("{}://{}{ping_path}", url.scheme, url.canonical_host());
        let challenges: Vec<Challenge> = self.challenges.iter().find(|(k, _)| *k == key).map(|(_, c)| c.clone()).unwrap_or_default();
        match &mut self.handlers {
            Handlers::RegistryToken(token) => {
                for _ in challenges.iter().filter(|c| c.scheme == "bearer") {
                    set_header(headers, "Authorization", format!("Bearer {token}"));
                }
            }
            Handlers::Credentials { auth, scopes, cached, client } => {
                for c in challenges.iter().filter(|c| c.scheme == "bearer") {
                    let token = bearer_token(transport, auth, *client, scopes, cached, c, url)?;
                    set_header(headers, "Authorization", format!("Bearer {token}"));
                }
                for _ in challenges.iter().filter(|c| c.scheme == "basic") {
                    if auth.username.is_empty() || auth.password.is_empty() {
                        return Err(RegistryError::Other("no basic auth credentials".to_owned()));
                    }
                    set_header(headers, "Authorization", basic_header(&auth.username, &auth.password));
                }
            }
        }
        Ok(())
    }
}

fn basic_header(user: &str, password: &str) -> String {
    format!("Basic {}", base64::encode(format!("{user}:{password}").as_bytes(), Alphabet::Standard))
}

/// `tokenHandler.AuthorizeRequest`'s token: the cached one while it
/// lasts, else a fresh one; a blob mount's `from` repository adds a pull
/// scope and is never cached. The login's store keeps a refresh token the
/// token service hands out as the identity token.
fn bearer_token(transport: &Transport, auth: &mut AuthConfig, client: TokenClient, scopes: &[String], cached: &mut Option<(String, SystemTime)>, challenge: &Challenge, url: &Url) -> Result<String, RegistryError> {
    let mut wanted = scopes.to_vec();
    let mut added = false;
    if let Some(from) = url.query_value("from").filter(|f| !f.is_empty()) {
        let scope = format!("repository:{from}:pull");
        if !wanted.contains(&scope) {
            wanted.push(scope);
            added = true;
        }
    }
    if let Some((token, expires)) = cached.as_ref()
        && !added
        && SystemTime::now() <= *expires
    {
        return Ok(token.clone());
    }
    let grant = fetch_token(transport, auth, client, &wanted, challenge)?;
    if let Some(refresh) = grant.refresh.filter(|_| client == TokenClient::Login) {
        auth.identity_token = refresh;
    }
    if !added {
        *cached = Some((grant.token.clone(), grant.expires));
    }
    Ok(grant.token)
}

/// A token service's answer: the token, when it expires, and a refresh
/// token when it handed one out.
struct Grant {
    token: String,
    expires: SystemTime,
    refresh: Option<String>,
}

/// `tokenHandler.fetchToken`.
fn fetch_token(transport: &Transport, auth: &AuthConfig, client: TokenClient, scopes: &[String], challenge: &Challenge) -> Result<Grant, RegistryError> {
    let Some(realm) = challenge.param("realm") else { return Err(RegistryError::Other("no realm specified for token auth challenge".to_owned())) };
    let realm = Url::parse(realm).unwrap_or(Url { scheme: String::new(), authority: String::new(), path: realm.to_owned(), query: String::new() });
    let service = challenge.param("service").unwrap_or("").to_owned();
    let ((response, _), oauth) = if auth.identity_token.is_empty() {
        let mut pairs = parse_query(&realm.query);
        if !service.is_empty() {
            pairs.push(("service".to_owned(), service));
        }
        for scope in scopes {
            pairs.push(("scope".to_owned(), scope.clone()));
        }
        if client == TokenClient::Login {
            pairs.push(("offline_token".to_owned(), "true".to_owned()));
            pairs.push(("client_id".to_owned(), client.id().to_owned()));
        }
        let mut headers = Vec::new();
        if !auth.username.is_empty() && !auth.password.is_empty() {
            pairs.push(("account".to_owned(), auth.username.clone()));
            headers.push(("Authorization".to_owned(), basic_header(&auth.username, &auth.password)));
        }
        let url = Url { query: encode_query(&pairs), ..realm };
        (exchange(transport, None, Outgoing { method: "GET", url, headers, body: Vec::new() }, Some(CLIENT_TIMEOUT)).map_err(Unanswered::into_error)?, false)
    } else {
        let form = vec![("scope".to_owned(), scopes.join(" ")), ("service".to_owned(), service), ("client_id".to_owned(), client.id().to_owned()), ("grant_type".to_owned(), "refresh_token".to_owned()), ("refresh_token".to_owned(), auth.identity_token.clone())];
        let headers = vec![("Content-Type".to_owned(), "application/x-www-form-urlencoded".to_owned())];
        (exchange(transport, None, Outgoing { method: "POST", url: realm, headers, body: encode_query(&form).into_bytes() }, Some(CLIENT_TIMEOUT)).map_err(Unanswered::into_error)?, true)
    };
    if !(200..=399).contains(&response.status) {
        return Err(handle_error_response(response));
    }
    let body = read_all(response)?;
    let undecodable = |e: String| RegistryError::Other(format!("unable to decode token response: {e}"));
    let (doc, _) = value::decode_members(&body).map_err(|e| undecodable(e.text()))?;
    let g = GoDecoder::new(if oauth { "auth.postTokenResponse" } else { "auth.getTokenResponse" });
    let mut token = String::new();
    let mut access = String::new();
    let mut refresh = String::new();
    let mut expires_in = 0i64;
    let mut issued = None;
    for (key, v) in g.object(&doc).map_err(undecodable)? {
        if !oauth && folds(key, "token") {
            token = g.string(v, "token", &token).map_err(undecodable)?;
        } else if folds(key, "access_token") {
            access = g.string(v, "access_token", &access).map_err(undecodable)?;
        } else if folds(key, "refresh_token") {
            refresh = g.string(v, "refresh_token", &refresh).map_err(undecodable)?;
        } else if folds(key, "expires_in") {
            expires_in = g.int(v, "expires_in", "int", expires_in).map_err(undecodable)?;
        } else if folds(key, "issued_at") {
            issued = match v {
                Value::Nil => issued,
                Value::Str(text) => Some(rfc3339(text).ok_or_else(|| undecodable(format!("parsing time {} as \"2006-01-02T15:04:05Z07:00\": cannot parse {} as \"2006\"", opts::go_quote(text), opts::go_quote(text))))?),
                other => return Err(undecodable(g.mismatch(other, "issued_at", "time.Time"))),
            };
        }
    }
    let refresh = (!refresh.is_empty() && !(oauth && refresh == auth.identity_token)).then_some(refresh);
    if oauth {
        token = access;
    } else {
        if !access.is_empty() {
            token = access;
        }
        if token.is_empty() {
            return Err(RegistryError::Other("authorization server did not include a token in the response".to_owned()));
        }
    }
    let lifetime = u64::try_from(expires_in).unwrap_or(0).max(MINIMUM_TOKEN_LIFETIME);
    let issued = issued.unwrap_or_else(SystemTime::now);
    Ok(Grant { token, expires: issued + Duration::from_secs(lifetime), refresh })
}

/// `time.Parse(time.RFC3339, …)`, as Unix time.
fn rfc3339(text: &str) -> Option<SystemTime> {
    let b = text.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> { text.get(from..from + len).filter(|s| s.bytes().all(|c| c.is_ascii_digit())).and_then(|s| s.parse().ok()) };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (year, month, day, hour, minute, second) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let mut at = 19;
    let mut nanos = 0u32;
    if b.get(at) == Some(&b'.') {
        let digits = b[at + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let frac = &text[at + 1..at + 1 + digits.min(9)];
        nanos = format!("{frac:0<9}").parse().ok()?;
        at += 1 + digits;
    }
    let offset = match b.get(at) {
        Some(b'Z' | b'z') if at + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) if at + 6 == b.len() && b[at + 3] == b':' => {
            let minutes = num(at + 1, 2)? * 60 + num(at + 4, 2)?;
            if *sign == b'+' { minutes * 60 } else { -minutes * 60 }
        }
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    let secs = u64::try_from(secs).ok()?;
    Some(UNIX_EPOCH + Duration::new(secs, nanos))
}

/// Docker's registry transport: the HTTP client for one certificate
/// setting, the `User-Agent` and the proxy settings.
#[derive(Debug)]
struct Transport {
    http: Rc<HttpClient>,
    user_agent: String,
}

/// A request as its caller makes it, before the transport's modifiers.
struct Outgoing {
    method: &'static str,
    url: Url,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// A request that got no answer: Go's `*url.Error` text, and the
/// authorizer's own error when it was the authorizer that failed, which
/// `translateV2AuthError` looks into.
#[derive(Debug)]
struct Unanswered {
    text: String,
    authorizer: Option<RegistryError>,
}

impl Unanswered {
    fn transport(text: String) -> Unanswered {
        Unanswered { text, authorizer: None }
    }

    fn into_error(self) -> RegistryError {
        RegistryError::Other(self.text)
    }
}

/// One request through Docker's registry transport: the `User-Agent`, the
/// authorizer when there is one, on each hop; Go's redirect rules.
/// Returns the response and the URL of the request that got it.
fn exchange(transport: &Transport, mut authorizer: Option<&mut Authorizer>, request: Outgoing, timeout: Option<Duration>) -> Result<(HttpResponse, Url), Unanswered> {
    let Outgoing { method: first_method, mut url, headers: mut base, mut body } = request;
    let mut method = first_method;
    let origin = url.canonical_host();
    let mut redirects = 0;
    loop {
        let mut hop = base.clone();
        set_header(&mut hop, "User-Agent", transport.user_agent.clone());
        if let Some(a) = authorizer.as_deref_mut()
            && let Err(e) = a.authorize(transport, &url, &mut hop)
        {
            return Err(Unanswered { text: url_error(first_method, &url.text(), &e.to_string()), authorizer: Some(e) });
        }
        let text = url.text();
        let response = transport.http.send(HttpRequest { method, url: &text, headers: &hop, body: &body }, timeout).map_err(|e| Unanswered::transport(url_error(first_method, &text, &send_error_text(&e, &url))))?;
        let redirect = matches!(response.status, 301 | 302 | 303 | 307 | 308);
        let Some(location) = response.header("Location").filter(|_| redirect).map(str::to_owned) else { return Ok((response, url)) };
        let next = url.resolve(&location);
        if redirects == MAX_REDIRECTS {
            return Err(Unanswered::transport(url_error(first_method, &next.text(), "stopped after 10 redirects")));
        }
        redirects += 1;
        if matches!(response.status, 301..=303) && method != "GET" && method != "HEAD" {
            method = "GET";
            body.clear();
        }
        if next.canonical_host() != origin {
            base.retain(|(k, _)| !k.eq_ignore_ascii_case("Authorization"));
        }
        url = next;
    }
}

/// An `APIEndpoint`: where a registry is reached, and its `TLSConfig`'s
/// certificates.
#[derive(Clone, Debug)]
struct Endpoint {
    scheme: &'static str,
    host: String,
    skip_verify: bool,
    /// The registry's certificate directory as read for a secure
    /// registry; empty for Docker Hub and an insecure registry.
    certs: Rc<TlsSettings>,
}

impl Endpoint {
    fn base(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }
}

/// A repository on one endpoint, with its authorized transport.
#[derive(Debug)]
struct Repository {
    transport: Transport,
    base: Url,
    name: String,
    authorizer: Authorizer,
}

/// Why a repository could not be reached.
enum Unreachable {
    /// The ping found plain HTTP where HTTPS was expected and the
    /// certificate was to be checked: `httpProtoError`, with its text.
    PlainHttp(String),
    Failed(String),
}

impl Repository {
    fn url(&self, path: &str, query: &str) -> Url {
        Url { path: format!("/v2/{}/{path}", self.name), query: query.to_owned(), ..self.base.clone() }
    }

    fn send(&mut self, method: &'static str, url: &Url, headers: Vec<(String, String)>, body: Vec<u8>) -> Result<HttpResponse, RegistryError> {
        exchange(&self.transport, Some(&mut self.authorizer), Outgoing { method, url: url.clone(), headers, body }, None).map(|(r, _)| r).map_err(Unanswered::into_error)
    }

    /// `manifests.Get` by tag or digest.
    fn manifest(&mut self, reference: &str) -> Result<Manifest, RegistryError> {
        let url = self.url(&format!("manifests/{reference}"), "");
        let accept = MANIFEST_MEDIA_TYPES.iter().map(|t| ("Accept".to_owned(), (*t).to_owned())).collect();
        let response = self.send("GET", &url, accept, Vec::new())?;
        if !(200..=399).contains(&response.status) {
            return Err(handle_error_response(response));
        }
        let content_type = response.header("Content-Type").unwrap_or("").to_owned();
        let body = read_all(response)?;
        Ok(unmarshal_manifest(&content_type, &body)?)
    }

    /// `blobs.Get`.
    fn blob(&mut self, digest: &str) -> Result<Vec<u8>, RegistryError> {
        if !reference_digest_ok(digest) {
            return Err(RegistryError::Other("invalid digest format".to_owned()));
        }
        let url = self.url(&format!("blobs/{digest}"), "");
        let response = self.send("GET", &url, Vec::new(), Vec::new())?;
        match response.status {
            200..=399 => Ok(read_all(response)?),
            404 => Err(RegistryError::Other("unknown blob".to_owned())),
            _ => Err(handle_error_response(response)),
        }
    }

    /// `manifests.Put`: by tag, else by the payload's digest.
    fn put(&mut self, tag: Option<&str>, media_type: &str, payload: &[u8]) -> Result<String, RegistryError> {
        let reference = match tag {
            Some(tag) => tag.to_owned(),
            None => {
                unmarshal_manifest(media_type, payload)?;
                digest_of(payload)
            }
        };
        let url = self.url(&format!("manifests/{reference}"), "");
        let response = self.send("PUT", &url, vec![("Content-Type".to_owned(), media_type.to_owned())], payload.to_vec())?;
        if !(200..=399).contains(&response.status) {
            return Err(handle_error_response(response));
        }
        let digest = response.header("Docker-Content-Digest").unwrap_or("").to_owned();
        validate_digest(&digest)?;
        Ok(digest)
    }

    /// `blobs.Create` with `WithMountFrom`, then `Stat` on a mount or
    /// `Cancel` on an upload the registry opened instead.
    fn mount(&mut self, from: &str, digest: &str) -> Result<Mounted, RegistryError> {
        let query = encode_query(&[("from".to_owned(), from.to_owned()), ("mount".to_owned(), digest.to_owned())]);
        let url = self.url("blobs/uploads/", &query);
        let response = self.send("POST", &url, Vec::new(), Vec::new())?;
        match response.status {
            201 => {
                let stat = self.url(&format!("blobs/{digest}"), "");
                let head = self.send("HEAD", &stat, Vec::new(), Vec::new())?;
                match head.status {
                    200..=399 => {
                        let Some(length) = head.header("Content-Length") else { return Err(RegistryError::Other(format!("missing content-length header for request: {}", stat.text()))) };
                        length.parse::<i64>().map_err(|_| RegistryError::Other(format!("error parsing content-length: strconv.ParseInt: parsing {}: invalid syntax", opts::go_quote(length))))?;
                        Ok(Mounted::Mounted)
                    }
                    404 => Err(RegistryError::Other("unknown blob".to_owned())),
                    _ => Err(handle_error_response(head)),
                }
            }
            202 => {
                let location = url.resolve(response.header("Location").unwrap_or(""));
                drop(response);
                let _ = self.send("DELETE", &location, Vec::new(), Vec::new());
                Ok(Mounted::Created)
            }
            _ => Err(handle_error_response(response)),
        }
    }
}

/// What a blob mount did.
#[derive(Debug, PartialEq, Eq)]
/// Why one endpoint refused a login, and whether it was the credentials
/// (`errdefs.IsUnauthorized`), which ends the login there.
struct LoginRefused {
    text: String,
    unauthorized: bool,
}

/// The host a login's server address names: `url.Parse` of it, with
/// `https://` first when it has no scheme of its own.
fn server_host(address: &str) -> String {
    let url = if address.starts_with("https://") || address.starts_with("http://") { address.to_owned() } else { format!("https://{address}") };
    let authority = Url::parse(&url).expect("the address has a scheme").authority;
    authority.rsplit('@').next().unwrap_or("").to_owned()
}

/// containerd's `errhttp.ToNative` of a status, as the error a failed
/// login wraps.
fn native_status_error(status: u16) -> String {
    match status {
        304 => "not modified".to_owned(),
        400 => "invalid argument".to_owned(),
        401 => "unauthorized".to_owned(),
        403 => "permission denied".to_owned(),
        404 => "not found".to_owned(),
        409 => "conflict".to_owned(),
        412 => "failed precondition".to_owned(),
        429 => "resource exhausted".to_owned(),
        500 => "internal".to_owned(),
        501 => "not implemented".to_owned(),
        503 => "unavailable".to_owned(),
        other => format!("unexpected status {other}"),
    }
}

pub enum Mounted {
    Mounted,
    /// The registry opened an upload instead (`ErrBlobCreated`).
    Created,
}

/// `httpproxy.FromEnvironment`, as Go's `http.ProxyFromEnvironment` reads it.
fn proxies_from_env(env: &super::Environment) -> Proxies {
    let any = |names: [&str; 2]| names.into_iter().find_map(|n| env.get(n)).unwrap_or("");
    Proxies::new(any(["HTTP_PROXY", "http_proxy"]), any(["HTTPS_PROXY", "https_proxy"]), any(["NO_PROXY", "no_proxy"]), env.get("REQUEST_METHOD").is_some())
}

/// Docker CLI's `RegistryClient` for `manifest`.
pub struct RegistryClient {
    insecure: bool,
    user_agent: String,
    proxies: Proxies,
    certs_dir: std::path::PathBuf,
    /// One HTTP client per certificate check and registry host.
    clients: Vec<((bool, String), Rc<HttpClient>)>,
}

impl RegistryClient {
    pub fn new(insecure: bool, user_agent: String, env: &super::Environment) -> RegistryClient {
        RegistryClient { insecure, user_agent, proxies: proxies_from_env(env), certs_dir: super::certs::certs_dir(env), clients: Vec::new() }
    }

    /// `Service.Endpoints`, with `--insecure` naming the registry an
    /// insecure one: HTTPS, and plain HTTP after it when the certificate
    /// is not checked. A secure registry's certificate directory is read
    /// for both; Docker Hub is HTTPS only, with the platform's roots.
    fn endpoints(&self, domain: &str, insecure: bool) -> Result<Vec<Endpoint>, String> {
        if domain == "docker.io" || domain == "index.docker.io" {
            return Ok(vec![Endpoint { scheme: "https", host: DOCKER_HUB_V2.to_owned(), skip_verify: false, certs: Rc::default() }]);
        }
        let mut certs = TlsSettings::default();
        if !insecure {
            super::certs::load(&self.certs_dir.join(domain), &mut certs)?;
        }
        let certs = Rc::new(certs);
        let mut list = vec![Endpoint { scheme: "https", host: domain.to_owned(), skip_verify: insecure, certs: certs.clone() }];
        if insecure {
            list.push(Endpoint { scheme: "http", host: domain.to_owned(), skip_verify: true, certs });
        }
        Ok(list)
    }

    /// `newDefaultRepositoryEndpoint`: the endpoint a push uses, HTTPS
    /// with the registry's certificates, unchecked under `--insecure`.
    fn push_endpoint(&self, domain: &str) -> Result<Endpoint, String> {
        let mut endpoint = self.endpoints(domain, false)?.remove(0);
        endpoint.skip_verify = self.insecure;
        Ok(endpoint)
    }

    fn http(&mut self, endpoint: &Endpoint) -> Result<Rc<HttpClient>, String> {
        let key = (endpoint.skip_verify, endpoint.host.clone());
        if let Some((_, client)) = self.clients.iter().find(|(k, _)| *k == key) {
            return Ok(client.clone());
        }
        let mut tls = (*endpoint.certs).clone();
        tls.verification = if endpoint.skip_verify { TlsVerification::Skip } else { TlsVerification::System };
        let client = Rc::new(HttpClient::new(&tls, CONNECT_TIMEOUT, self.proxies.clone()).map_err(|e| format!("ctrs client: the HTTPS client could not be made: {e}"))?);
        self.clients.push((key, client.clone()));
        Ok(client)
    }

    /// `getHTTPTransport`: the stored credentials, a ping for the
    /// registry's challenges, and the authorizer they choose.
    fn transport(&mut self, cli: &mut Cli, endpoint: &Endpoint, domain: &str, repo: &str, actions: &[&str]) -> Result<Repository, String> {
        let auth = auth::get(cli, domain).unwrap_or_default();
        let transport = Transport { http: self.http(endpoint)?, user_agent: self.user_agent.clone() };
        let base = Url::parse(&endpoint.base()).expect("an endpoint is an absolute URL");
        let ping = Url { path: "/v2/".to_owned(), ..base.clone() };
        let pinged = exchange(&transport, None, Outgoing { method: "GET", url: ping, headers: Vec::new(), body: Vec::new() }, Some(CLIENT_TIMEOUT));
        let (response, at) = pinged.map_err(|e| format!("failed to configure transport: error pinging v2 registry: {}", e.text))?;
        let challenges = response_challenges(&response);
        drop(response);
        let key = format!("{}://{}{}", at.scheme, at.canonical_host(), at.path);
        let handlers = if auth.registry_token.is_empty() {
            let actions = if actions.is_empty() { "pull".to_owned() } else { actions.join(",") };
            Handlers::Credentials { auth, scopes: vec![format!("repository:{repo}:{actions}")], cached: None, client: TokenClient::Manifest }
        } else {
            Handlers::RegistryToken(auth.registry_token)
        };
        Ok(Repository { transport, base, name: repo.to_owned(), authorizer: Authorizer { challenges: vec![(key, challenges)], handlers } })
    }

    /// `getRepositoryForReference`: a plain HTTP answer to an endpoint
    /// whose certificate is not checked retries it over HTTP, changing the
    /// endpoint for the caller too.
    fn repository(&mut self, cli: &mut Cli, endpoint: &mut Endpoint, domain: &str, repo: &str, actions: &[&str]) -> Result<Repository, Unreachable> {
        match self.transport(cli, endpoint, domain, repo, actions) {
            Ok(r) => Ok(r),
            Err(e) if !e.contains("server gave HTTP response to HTTPS client") => Err(Unreachable::Failed(e)),
            Err(e) if !endpoint.skip_verify => Err(Unreachable::PlainHttp(e)),
            Err(e) if endpoint.scheme != "https" => Err(Unreachable::Failed(e)),
            Err(_) => {
                endpoint.scheme = "http";
                self.transport(cli, endpoint, domain, repo, actions).map_err(Unreachable::Failed)
            }
        }
    }

    /// `Service.Auth` with no service options, as `loginClientSide` makes
    /// it: no registry is insecure, so each is tried over HTTPS with its
    /// certificate checked. Returns the identity token the token service
    /// handed out, else an empty one.
    pub fn login(&mut self, auth: &AuthConfig) -> Result<String, String> {
        let host = if auth.server_address.is_empty() { "index.docker.io".to_owned() } else { server_host(&auth.server_address) };
        let mut last = String::new();
        for endpoint in self.endpoints(&host, false)? {
            match self.login_v2(auth, &endpoint) {
                Ok(token) => return Ok(token),
                Err(refused) if refused.unauthorized => return Err(refused.text),
                Err(refused) => {
                    let shown = format!("{{{} {}}}", endpoint.base(), gotype::ADDRESS);
                    log::info("Error logging in to endpoint, trying next endpoint", &[("endpoint", &shown), ("error", &refused.text)]);
                    last = refused.text;
                }
            }
        }
        Err(last)
    }

    /// `loginV2`: a ping for the endpoint's challenges, then `/v2/` with
    /// the credentials they ask for.
    fn login_v2(&mut self, auth: &AuthConfig, endpoint: &Endpoint) -> Result<String, LoginRefused> {
        let refused = |text: String| LoginRefused { text, unauthorized: false };
        let transport = Transport { http: self.http(endpoint).map_err(refused)?, user_agent: self.user_agent.clone() };
        let base = Url::parse(&endpoint.base()).expect("an endpoint is an absolute URL");
        let v2 = Url { path: "/v2/".to_owned(), ..base };
        let get = || Outgoing { method: "GET", url: v2.clone(), headers: Vec::new(), body: Vec::new() };
        let (response, at) = exchange(&transport, None, get(), Some(CLIENT_TIMEOUT)).map_err(|e| refused(e.text))?;
        let challenges = response_challenges(&response);
        drop(response);
        let key = format!("{}://{}{}", at.scheme, at.canonical_host(), at.path);
        let handlers = Handlers::Credentials { auth: auth.clone(), scopes: Vec::new(), cached: None, client: TokenClient::Login };
        let mut authorizer = Authorizer { challenges: vec![(key, challenges)], handlers };
        let response = match exchange(&transport, Some(&mut authorizer), get(), Some(CLIENT_TIMEOUT)) {
            Ok((response, _)) => response,
            Err(e) => {
                let unauthorized = matches!(e.authorizer, Some(RegistryError::Error { code: "UNAUTHORIZED", .. }));
                return Err(LoginRefused { text: e.text, unauthorized });
            }
        };
        let status = response.status;
        if status != 200 {
            let text = format!("login attempt to {} failed with status: {status} {}: {}", v2.text(), super::api::status_reason(status), native_status_error(status));
            return Err(LoginRefused { text, unauthorized: status == 401 });
        }
        let Handlers::Credentials { auth, .. } = authorizer.handlers else { unreachable!("the login's handlers are credentials") };
        Ok(auth.identity_token)
    }

    /// `iterateEndpoints`.
    fn each_endpoint<T>(&mut self, cli: &mut Cli, named: &Named, mut fetch: impl FnMut(&mut Repository) -> Result<Option<T>, RegistryError>) -> Result<T, RegistryError> {
        let mut confirmed_tls: Vec<String> = Vec::new();
        for mut endpoint in self.endpoints(&named.domain, self.insecure).map_err(RegistryError::Other)? {
            if endpoint.scheme != "https" && confirmed_tls.contains(&endpoint.host) {
                continue;
            }
            if self.insecure {
                endpoint.skip_verify = true;
            }
            let mut repo = match self.repository(cli, &mut endpoint, &named.domain, &named.path, &[]) {
                Ok(repo) => repo,
                Err(Unreachable::PlainHttp(_)) => continue,
                Err(Unreachable::Failed(e)) => return Err(RegistryError::Other(e)),
            };
            if endpoint.scheme == "http" && !self.insecure {
                continue;
            }
            match fetch(&mut repo) {
                Ok(Some(found)) => return Ok(found),
                Ok(None) => {}
                Err(e) if e.continues() => {
                    if endpoint.scheme == "https" {
                        confirmed_tls.push(endpoint.host.clone());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(RegistryError::Other(format!("no such manifest: {}", named.full())))
    }

    /// `GetManifest`: a single-image manifest and its config's platform.
    pub fn get_manifest(&mut self, cli: &mut Cli, named: &Named) -> Result<ImageManifest, RegistryError> {
        self.each_endpoint(cli, named, |repo| {
            let manifest = repo.manifest(&manifest_reference(named)?)?;
            match manifest {
                Manifest::Schema2(doc) => image_manifest(repo, named, doc, false).map(Some),
                Manifest::Oci(doc) => image_manifest(repo, named, doc, true).map(Some),
                Manifest::List(_) => Err(RegistryError::Other(format!("{} is a manifest list", named.full()))),
            }
        })
    }

    /// `GetManifestList`: each manifest a list names, with the list's
    /// platform for it.
    pub fn get_manifest_list(&mut self, cli: &mut Cli, named: &Named) -> Result<Vec<ImageManifest>, RegistryError> {
        self.each_endpoint(cli, named, |repo| {
            let manifest = repo.manifest(&manifest_reference(named)?)?;
            let Manifest::List(list) = manifest else { return Err(RegistryError::Other(format!("unsupported manifest format: {}", go_print(&manifest)))) };
            check_digest(named, &list.canonical)?;
            let mut out = Vec::with_capacity(list.manifests.len());
            for entry in &list.manifests {
                if !reference_digest_ok(&entry.digest) {
                    return Err(RegistryError::Other("invalid digest format".to_owned()));
                }
                let child = repo.manifest(&entry.digest)?;
                let entry_ref = Named { digest: Some(entry.digest.clone()), ..named.clone() };
                let mut image = match child {
                    Manifest::Schema2(doc) => image_manifest(repo, &entry_ref, doc, false)?,
                    Manifest::Oci(doc) => image_manifest(repo, &entry_ref, doc, true)?,
                    Manifest::List(_) => return Err(RegistryError::Other("unsupported manifest type: *manifestlist.DeserializedManifestList".to_owned())),
                };
                let p = &entry.platform;
                image.descriptor.platform = Some(Platform { architecture: p.architecture.clone(), os: p.os.clone(), os_version: p.os_version.clone(), os_features: p.os_features.clone(), variant: p.variant.clone() });
                out.push(image);
            }
            Ok(if out.is_empty() { None } else { Some(out) })
        })
    }

    /// `MountBlob`: the blob `digest` of repository `from` into `target`'s
    /// repository.
    pub fn mount_blob(&mut self, cli: &mut Cli, from: &str, digest: &str, target: &Named) -> Result<Mounted, String> {
        let mut endpoint = self.push_endpoint(&target.domain)?;
        let mut repo = match self.repository(cli, &mut endpoint, &target.domain, &target.path, &["pull", "push"]) {
            Ok(repo) => repo,
            Err(Unreachable::PlainHttp(e) | Unreachable::Failed(e)) => return Err(e),
        };
        repo.mount(from, digest).map_err(|e| format!("failed to mount blob {from}@{digest} to {}: {e}", target.full()))
    }

    /// `PutManifest`: by `target`'s tag, else by the payload's digest.
    /// The payload's error is reported after the registry is reached, as
    /// in Docker.
    pub fn put_manifest(&mut self, cli: &mut Cli, target: &Named, payload: Result<(&str, &[u8]), String>) -> Result<String, String> {
        let mut endpoint = self.push_endpoint(&target.domain)?;
        let mut repo = match self.repository(cli, &mut endpoint, &target.domain, &target.path, &["pull", "push"]) {
            Ok(repo) => repo,
            Err(Unreachable::PlainHttp(e) | Unreachable::Failed(e)) => return Err(e),
        };
        let failed = |e: String| format!("failed to put manifest {}: {e}", target.full());
        let (media_type, payload) = payload.map_err(failed)?;
        repo.put(target.tag.as_deref(), media_type, payload).map_err(|e| failed(e.to_string()))
    }
}

/// `getManifestOptionsFromReference`: the tag, else the digest.
fn manifest_reference(named: &Named) -> Result<String, RegistryError> {
    named.tag.clone().or_else(|| named.digest.clone()).ok_or_else(|| RegistryError::Other(format!("image manifest for {} does not exist", opts::go_quote(&named.full()))))
}

/// `validateManifestDigest`'s check of a reference that names a digest.
fn check_digest(named: &Named, canonical: &[u8]) -> Result<(), RegistryError> {
    match &named.digest {
        Some(want) if *want != digest_of(canonical) => Err(RegistryError::Other(format!("manifest verification failed for digest {want}"))),
        _ => Ok(()),
    }
}

/// `pullManifestSchemaV2` and `pullManifestOCISchema`.
fn image_manifest(repo: &mut Repository, named: &Named, doc: ImageDoc, oci: bool) -> Result<ImageManifest, RegistryError> {
    let media_type = if oci { OCI_MANIFEST } else { DOCKER_MANIFEST };
    check_digest(named, &doc.canonical)?;
    let config = repo.blob(&doc.config.digest)?;
    if !verifies(&doc.config.digest, &config) {
        return Err(RegistryError::Other(format!("image config verification failed for digest {}", doc.config.digest)));
    }
    let platform = platform_from_config(&config)?;
    let descriptor = Descriptor { media_type: media_type.to_owned(), digest: digest_of(&doc.canonical), size: doc.canonical.len() as i64, platform: Some(platform), ..Descriptor::default() };
    let raw = doc.canonical.clone();
    let (schema2, oci_doc) = if oci { (None, Some(doc)) } else { (Some(doc), None) };
    Ok(ImageManifest { reference: Some(named.clone()), descriptor, raw, schema2, oci: oci_doc })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_parse_as_distribution_parses_them() {
        let c = parse_challenge(r#"Bearer realm="https://auth.example/token",service="registry.example",scope="repository:a/b:pull""#).unwrap();
        assert_eq!(c.scheme, "bearer");
        assert_eq!(c.param("realm"), Some("https://auth.example/token"));
        assert_eq!(c.param("scope"), Some("repository:a/b:pull"));
        let c = parse_challenge(r#"Basic realm="c\"10""#).unwrap();
        assert_eq!((c.scheme.as_str(), c.param("realm")), ("basic", Some("c\"10")));
        assert!(parse_challenge("=x").is_none());
    }

    #[test]
    fn query_encoding_sorts_and_escapes_as_url_values() {
        let q = encode_query(&[("service".into(), "r.example".into()), ("scope".into(), "repository:a/b:pull,push".into()), ("account".into(), "u s".into())]);
        assert_eq!(q, "account=u+s&scope=repository%3Aa%2Fb%3Apull%2Cpush&service=r.example");
        let url = Url::parse("https://r.example/v2/x/blobs/uploads/?from=c10%2Fapp&mount=sha256%3Aab").unwrap();
        assert_eq!(url.query_value("from").as_deref(), Some("c10/app"));
    }

    #[test]
    fn decoded_errors_keep_distributions_types() {
        let list = decode_errors(br#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown","detail":{"Tag":"x"}}]}"#).unwrap();
        let e = RegistryError::Errors(list);
        assert_eq!(e.to_string(), "manifest unknown: manifest unknown");
        assert!(e.continues());
        let bare = RegistryError::Errors(decode_errors(br#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}"#).unwrap());
        assert_eq!(bare.to_string(), "manifest unknown");
        assert!(!bare.continues(), "a bare errcode.ErrorCode does not continue, as in Docker");
        let two = RegistryError::Errors(decode_errors(br#"{"errors":[{"code":"FOO","message":"x"},{"code":"DENIED"}]}"#).unwrap());
        assert_eq!(two.to_string(), "errors:\nunknown: x\ndenied\n");
    }

    #[test]
    fn time_and_digests_check_as_go_does() {
        assert_eq!(rfc3339("1970-01-02T00:00:01Z"), Some(UNIX_EPOCH + Duration::from_secs(86_401)));
        assert_eq!(rfc3339("1970-01-01T01:00:00.5+01:00"), Some(UNIX_EPOCH + Duration::new(0, 500_000_000)));
        assert_eq!(rfc3339("yesterday"), None);
        assert_eq!(validate_digest(""), Err("invalid checksum digest format".to_owned()));
        assert_eq!(validate_digest("sha256:abc"), Err("invalid checksum digest length".to_owned()));
        assert_eq!(validate_digest("md5:0123"), Err("unsupported digest algorithm".to_owned()));
        assert!(validate_digest(&digest_of(b"x")).is_ok());
    }
}
