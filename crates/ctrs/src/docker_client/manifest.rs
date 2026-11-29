//! `manifest inspect`, `create`, `annotate`, `push` and `rm`: Docker CLI
//! 29.10.0's `cli/command/manifest`, with its local manifest list store
//! (`cli/manifest/store`, `<config>/manifests/<list>/<manifest>`) and its
//! `types.ImageManifest`, over the registry client in `registry_client`.
//! None of them uses the engine.

use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::path::PathBuf;

use super::api;
use super::base64;
use super::base64::Alphabet;
use super::flags::Spec;
use super::opts;
use super::reference::Named;
use super::registry_client;
use super::registry_client::GoDecoder;
use super::registry_client::ImageDoc;
use super::registry_client::ListDoc;
use super::registry_client::ListEntry;
use super::registry_client::Mounted;
use super::registry_client::PlatformSpec;
use super::registry_client::RegistryClient;
use super::value;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::Command;
use super::CommandSpec;
use super::Failure;
use super::Section;
use super::Serve;

pub const COMMANDS: &[Command] = &[
    Command { name: "annotate", aliases: &[], summary: "Add additional information to a local image manifest", section: Section::Other, serve: Serve::Native(annotate) },
    Command { name: "create", aliases: &[], summary: "Create a local manifest list for annotating and pushing to a registry", section: Section::Other, serve: Serve::Native(create) },
    Command { name: "inspect", aliases: &[], summary: "Display an image manifest, or manifest list", section: Section::Other, serve: Serve::Native(inspect) },
    Command { name: "push", aliases: &[], summary: "Push a manifest list to a repository", section: Section::Other, serve: Serve::Native(push) },
    Command { name: "rm", aliases: &[], summary: "Delete one or more manifest lists from local storage", section: Section::Other, serve: Serve::Native(rm) },
];

/// The parent command's usage, which Docker prints whole: its long
/// description and the experimental note before the commands.
pub fn group_usage(path: &str) -> String {
    let program = path.strip_suffix(" manifest").unwrap_or(path);
    let mut out = format!(
        "Usage:  {path} COMMAND\n\nThe **{program} manifest** command has subcommands for managing image manifests and\nmanifest lists. A manifest list allows you to use one name to refer to the same image\nbuilt for multiple architectures.\n\nTo see help for a subcommand, use:\n\n    {program} manifest CMD --help\n\nFor full details on using docker manifest lists, see the registry v2 specification.\n\n{}\nCommands:\n",
        experimental(&format!("{program} manifest"))
    );
    for c in COMMANDS {
        out.push_str(&format!("  {:<11} {}\n", c.name, c.summary));
    }
    out.push_str(&format!("\nRun '{path} COMMAND --help' for more information on a command.\n"));
    out
}

fn experimental(command: &str) -> String {
    format!("EXPERIMENTAL:\n  {command} is an experimental feature.\n  Experimental features provide early access to product functionality. These\n  features may change between releases without warning, or can be removed from a\n  future release. Learn more about experimental features in our documentation:\n  https://docs.docker.com/go/experimental/\n")
}

const INSPECT_FLAGS: &[Spec] = &[Spec::bool("insecure", None), Spec::bool("verbose", Some('v'))];
const CREATE_FLAGS: &[Spec] = &[Spec::bool("amend", Some('a')), Spec::bool("insecure", None)];
const ANNOTATE_FLAGS: &[Spec] = &[Spec::value("arch", None, "string"), Spec::value("os", None, "string"), Spec::checked("os-features", None, "strings", check_slice), Spec::value("os-version", None, "string"), Spec::value("variant", None, "string")];
const PUSH_FLAGS: &[Spec] = &[Spec::bool("insecure", None), Spec::bool("purge", Some('p'))];

fn check_slice(value: &str) -> Result<(), String> {
    opts::string_slice(&[value]).map(drop)
}

const INSPECT: CommandSpec = CommandSpec { path: "manifest inspect", usage: "manifest inspect [OPTIONS] [MANIFEST_LIST] MANIFEST", help: INSPECT_HELP, flags: INSPECT_FLAGS, arity: Arity::Between(1, 2), interspersed: true, older_help: None };
const CREATE: CommandSpec = CommandSpec { path: "manifest create", usage: "manifest create MANIFEST_LIST MANIFEST [MANIFEST...]", help: CREATE_HELP, flags: CREATE_FLAGS, arity: Arity::AtLeast(2), interspersed: true, older_help: None };
const ANNOTATE: CommandSpec = CommandSpec { path: "manifest annotate", usage: "manifest annotate [OPTIONS] MANIFEST_LIST MANIFEST", help: ANNOTATE_HELP, flags: ANNOTATE_FLAGS, arity: Arity::Exactly(2), interspersed: true, older_help: None };
const PUSH: CommandSpec = CommandSpec { path: "manifest push", usage: "manifest push [OPTIONS] MANIFEST_LIST", help: PUSH_HELP, flags: PUSH_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const RM: CommandSpec = CommandSpec { path: "manifest rm", usage: "manifest rm MANIFEST_LIST [MANIFEST_LIST...]", help: RM_HELP, flags: &[], arity: Arity::AtLeast(1), interspersed: true, older_help: None };

/// `ocispec.Platform`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Platform {
    pub architecture: String,
    pub os: String,
    pub os_version: String,
    pub os_features: Vec<String>,
    pub variant: String,
}

/// `ocispec.Descriptor`.
#[derive(Clone, Debug, Default)]
pub struct Descriptor {
    pub media_type: String,
    pub digest: String,
    pub size: i64,
    pub urls: Vec<String>,
    pub annotations: Vec<(String, String)>,
    pub data: Vec<u8>,
    pub platform: Option<Platform>,
    pub artifact_type: String,
}

/// `types.ImageManifest`: one image manifest of a list, local or remote.
#[derive(Clone, Debug, Default)]
pub struct ImageManifest {
    pub reference: Option<Named>,
    pub descriptor: Descriptor,
    /// The manifest's bytes as the registry served them.
    pub raw: Vec<u8>,
    pub schema2: Option<ImageDoc>,
    pub oci: Option<ImageDoc>,
}

impl ImageManifest {
    fn reference_text(&self) -> String {
        self.reference.as_ref().map_or_else(|| "<nil>".to_owned(), Named::full)
    }

    /// `Payload`: the media type and canonical bytes.
    fn payload(&self) -> Result<(&'static str, &[u8]), String> {
        match (&self.schema2, &self.oci) {
            (Some(doc), _) => Ok((registry_client::DOCKER_MANIFEST, &doc.canonical)),
            (None, Some(doc)) => Ok((registry_client::OCI_MANIFEST, &doc.canonical)),
            (None, None) => Err(format!("{} has no payload", self.reference_text())),
        }
    }

    /// `Blobs`: the digests the manifest references.
    fn blobs(&self) -> Vec<String> {
        self.schema2.as_ref().or(self.oci.as_ref()).map(ImageDoc::references).unwrap_or_default()
    }

    /// `json.Marshal`.
    fn to_json(&self) -> String {
        let mut out = String::from("{\"Ref\":");
        match &self.reference {
            Some(r) => value::json_string(&mut out, &r.full(), true),
            None => out.push_str("null"),
        }
        out.push_str(",\"Descriptor\":");
        out.push_str(&descriptor_json(&self.descriptor));
        if !self.raw.is_empty() {
            out.push_str(",\"Raw\":");
            value::json_string(&mut out, &base64::encode(&self.raw, Alphabet::Standard), true);
        }
        for (name, doc) in [("SchemaV2Manifest", &self.schema2), ("OCIManifest", &self.oci)] {
            if let Some(doc) = doc {
                out.push_str(&format!(",\"{name}\":"));
                out.push_str(&String::from_utf8_lossy(&compact_html(&doc.canonical)));
            }
        }
        out.push('}');
        out
    }
}

fn descriptor_json(d: &Descriptor) -> String {
    let text = |s: &str| {
        let mut out = String::new();
        value::json_string(&mut out, s, true);
        out
    };
    let mut fields = vec![format!("\"mediaType\":{}", text(&d.media_type)), format!("\"digest\":{}", text(&d.digest)), format!("\"size\":{}", d.size)];
    if !d.urls.is_empty() {
        fields.push(format!("\"urls\":[{}]", d.urls.iter().map(|u| text(u)).collect::<Vec<_>>().join(",")));
    }
    if !d.annotations.is_empty() {
        fields.push(format!("\"annotations\":{}", registry_client::json_map(&d.annotations)));
    }
    if !d.data.is_empty() {
        fields.push(format!("\"data\":{}", text(&base64::encode(&d.data, Alphabet::Standard))));
    }
    if let Some(p) = &d.platform {
        let mut pf = vec![format!("\"architecture\":{}", text(&p.architecture)), format!("\"os\":{}", text(&p.os))];
        if !p.os_version.is_empty() {
            pf.push(format!("\"os.version\":{}", text(&p.os_version)));
        }
        if !p.os_features.is_empty() {
            pf.push(format!("\"os.features\":[{}]", p.os_features.iter().map(|f| text(f)).collect::<Vec<_>>().join(",")));
        }
        if !p.variant.is_empty() {
            pf.push(format!("\"variant\":{}", text(&p.variant)));
        }
        fields.push(format!("\"platform\":{{{}}}", pf.join(",")));
    }
    if !d.artifact_type.is_empty() {
        fields.push(format!("\"artifactType\":{}", text(&d.artifact_type)));
    }
    format!("{{{}}}", fields.join(","))
}

/// The encoder's compaction of a `MarshalJSON` result: space dropped and
/// `<`, `>`, `&`, U+2028 and U+2029 escaped in strings.
fn compact_html(src: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(&value::compact(src)).into_owned();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in text.chars() {
        if in_string {
            match c {
                '<' | '>' | '&' | '\u{2028}' | '\u{2029}' if !escaped => out.push_str(&format!("\\u{:04x}", c as u32)),
                _ => out.push(c),
            }
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
        }
        out.push(c);
    }
    out.into_bytes()
}

/// `json.Indent`: what follows the value is kept as it was.
fn go_indent(src: &[u8], indent: &str) -> Vec<u8> {
    let end = src.iter().rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n')).map_or(0, |i| i + 1);
    let mut out = value::indent(&src[..end], indent);
    out.extend_from_slice(&src[end..]);
    out
}

/// `normalizeReference`: a name without a tag or digest gets `latest`.
fn normalize(text: &str) -> Result<Named, String> {
    let named = Named::parse(text)?;
    Ok(if named.digest.is_some() { named } else { named.tag_name_only() })
}

/// `makeFilesafeName`.
fn filesafe(reference: &str) -> String {
    reference.replace(':', "-").replace('/', "_")
}

/// A store lookup's failure: Docker's not-found, or another error.
enum StoreError {
    NotFound(String),
    Other(String),
}

impl StoreError {
    fn text(self) -> String {
        match self {
            StoreError::NotFound(text) | StoreError::Other(text) => text,
        }
    }
}

impl From<StoreError> for Failure {
    fn from(e: StoreError) -> Self {
        Failure::general(e.text())
    }
}

/// `store.NewStore(<config>/manifests)`.
struct Store {
    root: PathBuf,
}

impl Store {
    fn new(cli: &Cli) -> Store {
        Store { root: cli.config_dir.join("manifests") }
    }

    fn list_dir(&self, list: &Named) -> PathBuf {
        self.root.join(filesafe(&list.full()))
    }

    fn get(&self, list: &Named, manifest: &Named) -> Result<ImageManifest, StoreError> {
        self.read(&manifest.full(), &self.list_dir(list).join(filesafe(&manifest.full())))
    }

    /// `GetList`: every manifest of the list, in file name order; a list
    /// with no directory is not found.
    fn get_list(&self, list: &Named) -> Result<Vec<ImageManifest>, StoreError> {
        let dir = self.list_dir(list);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(StoreError::NotFound(format!("No such manifest: {}", list.full()))),
            Err(e) => return Err(StoreError::Other(format!("open {}: {}", dir.display(), super::errno_text(&e)))),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| StoreError::Other(format!("readdirent {}: {}", dir.display(), super::errno_text(&e))))?;
            names.push(entry.file_name());
        }
        names.sort();
        names.into_iter().map(|name| self.read(&list.full(), &dir.join(name))).collect()
    }

    /// `getFromFilename`.
    fn read(&self, reference: &str, path: &Path) -> Result<ImageManifest, StoreError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(StoreError::NotFound(format!("No such manifest: {reference}"))),
            Err(e) => return Err(StoreError::Other(format!("read {}: {}", path.display(), super::errno_text(&e)))),
        };
        decode_stored(&bytes, path).map_err(StoreError::Other)
    }

    /// `Save`: the list's directory, then the manifest's file, written
    /// whole before it replaces any file there.
    fn save(&self, list: &Named, manifest: &Named, image: &ImageManifest) -> Result<(), String> {
        let dir = self.list_dir(list);
        std::fs::DirBuilder::new().recursive(true).mode(0o755).create(&dir).map_err(|e| format!("mkdir {}: {}", dir.display(), super::errno_text(&e)))?;
        let path = dir.join(filesafe(&manifest.full()));
        let temp = self.root.join(format!(".{}.{}.tmp", filesafe(&manifest.full()), std::process::id()));
        let written = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o644).open(&temp).and_then(|mut f| {
            io::Write::write_all(&mut f, image.to_json().as_bytes())?;
            f.sync_all()
        });
        if let Err(e) = written.and_then(|()| std::fs::rename(&temp, &path)) {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("open {}: {}", path.display(), super::errno_text(&e)));
        }
        Ok(())
    }

    /// `Remove`: the list's directory and everything in it.
    fn remove(&self, list: &Named) -> Result<(), String> {
        let dir = self.list_dir(list);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("unlinkat {}: {}", dir.display(), super::errno_text(&e))),
        }
    }
}

/// A stored manifest file, as `json.Unmarshal` decodes it into
/// `types.ImageManifest` beside the deprecated `Digest` and `Platform`
/// fields older Docker CLIs wrote; a file with a `Digest` gets its
/// descriptor from it, checked against the payload.
fn decode_stored(bytes: &[u8], path: &Path) -> Result<ImageManifest, String> {
    let g = GoDecoder::new("struct { types.ImageManifest; Digest digest.Digest; Platform *manifestlist.PlatformSpec }");
    let doc = registry_client::unmarshal(bytes)?;
    let entries = g.object(&doc)?.to_vec();
    let spans = member_spans(bytes);
    let mut out = ImageManifest::default();
    let mut old_digest = String::new();
    let mut old_platform: Option<PlatformSpec> = None;
    for (i, (key, v)) in entries.iter().enumerate() {
        let span = spans.get(i).map(|r| &bytes[r.clone()]).unwrap_or_default();
        if registry_client::folds(key, "Ref") {
            out.reference = match v {
                Value::Nil => None,
                Value::Str(text) => Some(parse_named(text)?),
                _ => return Err(format!("invalid named reference bytes: {}: json: cannot unmarshal {} into Go value of type string", String::from_utf8_lossy(span), registry_client::kind(v))),
            };
        } else if registry_client::folds(key, "Descriptor") {
            out.descriptor = decode_descriptor(&g, v, out.descriptor.clone())?;
        } else if registry_client::folds(key, "Raw") {
            out.raw = match v {
                Value::Nil => Vec::new(),
                Value::Str(text) => base64::decode(text).map_err(|e| format!("json: cannot unmarshal string into Go struct field .ImageManifest.Raw of type []uint8: {e}"))?,
                other => return Err(g.mismatch(other, "ImageManifest.Raw", "[]uint8")),
            };
        } else if registry_client::folds(key, "SchemaV2Manifest") {
            out.schema2 = match v {
                Value::Nil => None,
                _ => Some(registry_client::schema2_from_json(span)?),
            };
        } else if registry_client::folds(key, "OCIManifest") {
            out.oci = match v {
                Value::Nil => None,
                _ => Some(registry_client::oci_from_json(span)?),
            };
        } else if registry_client::folds(key, "Digest") {
            old_digest = g.string(v, "Digest", &old_digest)?;
        } else if registry_client::folds(key, "Platform") {
            old_platform = match v {
                Value::Nil => None,
                _ => Some(g.platform_spec(v, "Platform", old_platform.unwrap_or_default())?),
            };
        }
    }
    if !old_digest.is_empty() {
        let (media_type, raw) = out.payload()?;
        let actual = registry_client::digest_of(raw);
        if actual != old_digest {
            return Err(format!("invalid manifest file {}: image manifest digest mismatch ({old_digest} != {actual})", path.display()));
        }
        out.descriptor = Descriptor { digest: old_digest, size: raw.len() as i64, media_type: media_type.to_owned(), platform: old_platform.map(|p| oci_platform(&p)), ..Descriptor::default() };
    }
    Ok(out)
}

/// `reference.ParseNamed`: a reference already in its canonical form.
fn parse_named(text: &str) -> Result<Named, String> {
    let named = Named::parse(text)?;
    if named.full() != text {
        return Err("repository name must be canonical".to_owned());
    }
    Ok(named)
}

fn decode_descriptor(g: &GoDecoder, v: &Value, mut out: Descriptor) -> Result<Descriptor, String> {
    let entries = match v {
        Value::Map(entries) => entries,
        Value::Nil => return Ok(out),
        other => return Err(g.mismatch(other, "ImageManifest.Descriptor", "v1.Descriptor")),
    };
    let at = |name: &str| format!("ImageManifest.Descriptor.{name}");
    for (key, x) in entries {
        if registry_client::folds(key, "mediaType") {
            out.media_type = g.string(x, &at("mediaType"), &out.media_type)?;
        } else if registry_client::folds(key, "digest") {
            out.digest = g.string(x, &at("digest"), &out.digest)?;
        } else if registry_client::folds(key, "size") {
            out.size = g.int(x, &at("size"), "int64", out.size)?;
        } else if registry_client::folds(key, "urls") {
            out.urls = g.strings(x, &at("urls"))?;
        } else if registry_client::folds(key, "annotations") {
            out.annotations = g.string_map(x, &at("annotations"))?;
        } else if registry_client::folds(key, "data") {
            out.data = match x {
                Value::Nil => Vec::new(),
                Value::Str(text) => base64::decode(text).map_err(|e| format!("json: cannot unmarshal string into Go struct field {} of type []uint8: {e}", g.field(&at("data"))))?,
                other => return Err(g.mismatch(other, &at("data"), "[]uint8")),
            };
        } else if registry_client::folds(key, "platform") {
            out.platform = match x {
                Value::Nil => None,
                _ => Some(g.platform(x, &at("platform"), out.platform.unwrap_or_default())?),
            };
        } else if registry_client::folds(key, "artifactType") {
            out.artifact_type = g.string(x, &at("artifactType"), &out.artifact_type)?;
        }
    }
    Ok(out)
}

/// The byte ranges of a valid top-level object's member values, in order.
fn member_spans(bytes: &[u8]) -> Vec<std::ops::Range<usize>> {
    let space = |i: &mut usize| {
        while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t' | b'\r' | b'\n') {
            *i += 1;
        }
    };
    let mut out = Vec::new();
    let mut i = 0;
    space(&mut i);
    if bytes.get(i) != Some(&b'{') {
        return out;
    }
    i += 1;
    loop {
        space(&mut i);
        if bytes.get(i) != Some(&b'"') {
            return out;
        }
        let Ok((_, key_len)) = value::decode(&bytes[i..]) else { return out };
        i += key_len;
        space(&mut i);
        i += 1;
        space(&mut i);
        let Ok((_, len)) = value::decode(&bytes[i..]) else { return out };
        out.push(i..i + len);
        i += len;
        space(&mut i);
        if bytes.get(i) != Some(&b',') {
            return out;
        }
        i += 1;
    }
}

fn oci_platform(p: &PlatformSpec) -> Platform {
    Platform { architecture: p.architecture.clone(), os: p.os.clone(), os_version: p.os_version.clone(), os_features: p.os_features.clone(), variant: p.variant.clone() }
}

fn registry(cli: &Cli, insecure: bool) -> RegistryClient {
    RegistryClient::new(insecure, api::user_agent(), &cli.env)
}

/// `getManifest`: the list's local copy when it has the registry's bytes,
/// else the registry's.
fn manifest_for_list(cli: &mut Cli, store: &Store, client: &mut RegistryClient, list: &Named, named: &Named) -> Result<ImageManifest, Failure> {
    match store.get(list, named) {
        Ok(local) if !local.raw.is_empty() => Ok(local),
        Ok(_) | Err(StoreError::NotFound(_)) => client.get_manifest(cli, named).map_err(|e| Failure::general(e.to_string())),
        Err(e) => Err(e.into()),
    }
}

fn print_manifest(cli: &mut Cli, manifest: &ImageManifest, verbose: bool) -> Result<(), Failure> {
    let text = if verbose { value::indent(manifest.to_json().as_bytes(), "\t") } else { go_indent(manifest.payload().map_err(Failure::general)?.1, "\t") };
    let mut text = String::from_utf8_lossy(&text).into_owned();
    text.push('\n');
    cli.out(&text)
}

fn print_manifest_list(cli: &mut Cli, named: &Named, list: &[ImageManifest], verbose: bool) -> Result<(), Failure> {
    if verbose {
        let json = format!("[{}]", list.iter().map(ImageManifest::to_json).collect::<Vec<_>>().join(","));
        let mut text = String::from_utf8_lossy(&value::indent(json.as_bytes(), "\t")).into_owned();
        text.push('\n');
        return cli.out(&text);
    }
    let mut entries = Vec::with_capacity(list.len());
    for image in list {
        entries.push(manifest_descriptor(named, image).map_err(|e| Failure::general(format!("failed to assemble ManifestDescriptor: {e}")))?);
    }
    let doc = ListDoc::from_entries(entries);
    let mut text = String::from_utf8_lossy(&doc.canonical).into_owned();
    text.push('\n');
    cli.out(&text)
}

/// `buildManifestDescriptor`: the list entry for `image` in `target`'s
/// list, which must be on the same registry.
fn manifest_descriptor(target: &Named, image: &ImageManifest) -> Result<ListEntry, String> {
    let domain = image.reference.as_ref().map_or("", |r| r.domain.as_str());
    if domain != target.domain {
        return Err(format!("cannot use source images from a different registry than the target image: {domain} != {}", target.domain));
    }
    let d = &image.descriptor;
    let platform = d.platform.as_ref().map(|p| PlatformSpec { architecture: p.architecture.clone(), os: p.os.clone(), os_version: p.os_version.clone(), os_features: p.os_features.clone(), variant: p.variant.clone(), features: Vec::new() }).unwrap_or_default();
    registry_client::validate_digest(&d.digest).map_err(|e| format!("digest parse of image {} failed: {e}", opts::go_quote(&image.reference_text())))?;
    Ok(ListEntry { media_type: d.media_type.clone(), size: d.size, digest: d.digest.clone(), platform, ..ListEntry::default() })
}

fn inspect(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &INSPECT, args)? else { return Ok(()) };
    let (list, reference) = match parsed.args.as_slice() {
        [one] => (None, one.clone()),
        [list, one] => (Some(list.clone()), one.clone()),
        _ => unreachable!("the arity allows one or two"),
    };
    let verbose = parsed.bool("verbose");
    let named = normalize(&reference).map_err(Failure::general)?;
    let store = Store::new(cli);
    if let Some(list) = list {
        let list = normalize(&list).map_err(Failure::general)?;
        let image = store.get(&list, &named)?;
        return print_manifest(cli, &image, verbose);
    }
    if let Ok(local) = store.get_list(&named) {
        return print_manifest_list(cli, &named, &local, verbose);
    }
    let mut client = registry(cli, parsed.bool("insecure"));
    if let Ok(image) = client.get_manifest(cli, &named) {
        return print_manifest(cli, &image, verbose);
    }
    let list = client.get_manifest_list(cli, &named).map_err(|e| Failure::general(e.to_string()))?;
    print_manifest_list(cli, &named, &list, verbose)
}

fn create(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &CREATE, args)? else { return Ok(()) };
    let name = &parsed.args[0];
    let target = normalize(name).map_err(|e| Failure::general(format!("error parsing name for manifest list {name}: {e}")))?;
    let store = Store::new(cli);
    match store.get_list(&target) {
        Err(StoreError::NotFound(_)) => {}
        Err(e) => return Err(e.into()),
        Ok(_) if !parsed.bool("amend") => return Err(Failure::general("refusing to amend an existing manifest list with no --amend flag")),
        Ok(_) => {}
    }
    let mut client = registry(cli, parsed.bool("insecure"));
    for reference in &parsed.args[1..] {
        let named = normalize(reference).map_err(Failure::general)?;
        let image = manifest_for_list(cli, &store, &mut client, &target, &named)?;
        store.save(&target, &named, &image).map_err(Failure::general)?;
    }
    cli.out(&format!("Created manifest list {}\n", target.full()))
}

fn annotate(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &ANNOTATE, args)? else { return Ok(()) };
    let (list_text, image_text) = (&parsed.args[0], &parsed.args[1]);
    let target = normalize(list_text).map_err(|e| Failure::general(format!("annotate: error parsing name for manifest list {list_text}: {e}")))?;
    let named = normalize(image_text).map_err(|e| Failure::general(format!("annotate: error parsing name for manifest {image_text}: {e}")))?;
    let store = Store::new(cli);
    let mut image = match store.get(&target, &named) {
        Ok(image) => image,
        Err(StoreError::NotFound(_)) => return Err(Failure::general(format!("manifest for image {image_text} does not exist in {list_text}"))),
        Err(e) => return Err(e.into()),
    };
    let features = opts::string_slice(&parsed.all("os-features")).map_err(Failure::general)?;
    let platform = image.descriptor.platform.get_or_insert_with(Platform::default);
    let set = |field: &mut String, flag: &str| {
        if let Some(v) = parsed.last(flag).filter(|v| !v.is_empty()) {
            *field = v.to_owned();
        }
    };
    set(&mut platform.os, "os");
    set(&mut platform.architecture, "arch");
    for feature in features {
        if !platform.os_features.contains(&feature) {
            platform.os_features.push(feature);
        }
    }
    set(&mut platform.variant, "variant");
    set(&mut platform.os_version, "os-version");
    if platform.os.is_empty() || platform.architecture.is_empty() {
        return Err(Failure::general(format!("manifest entry for image has missing os/architecture: {}/{}", opts::go_quote(&platform.os), opts::go_quote(&platform.architecture))));
    }
    check_platform(&format_all(platform)).map_err(|e| Failure::general(format!("manifest entry for image has invalid platform: {e}")))?;
    store.save(&target, &named, &image).map_err(Failure::general)
}

/// containerd/platforms' `FormatAll`.
fn format_all(p: &Platform) -> String {
    if p.os.is_empty() {
        return "unknown".to_owned();
    }
    if p.os_version.is_empty() && p.os_features.is_empty() {
        return path_join(&[&p.os, &p.architecture, &p.variant]);
    }
    let encode = |v: &str| v.replace('%', "%25").replace('+', "%2B").replace('(', "%28").replace(')', "%29").replace('/', "%2F");
    let mut features: Vec<&String> = p.os_features.iter().collect();
    features.sort();
    features.dedup();
    let formatted = features.iter().filter(|f| !f.is_empty()).map(|f| encode(f)).collect::<Vec<_>>().join("+");
    let mut head = p.os.clone();
    let version = encode(&p.os_version);
    if !version.is_empty() || !formatted.is_empty() {
        head.push('(');
        head.push_str(&version);
        if !formatted.is_empty() {
            head.push('+');
            head.push_str(&formatted);
        }
        head.push(')');
    }
    path_join(&[&head, &p.architecture, &p.variant])
}

/// Go's `path.Join`.
fn path_join(elements: &[&str]) -> String {
    let joined = elements.iter().filter(|e| !e.is_empty()).copied().collect::<Vec<_>>().join("/");
    if joined.is_empty() {
        return String::new();
    }
    let rooted = joined.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if rooted => {}
            other => parts.push(other),
        }
    }
    let body = parts.join("/");
    match (rooted, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".to_owned(),
        (false, false) => body,
    }
}

/// containerd/platforms' `Parse`, for its errors.
fn check_platform(spec: &str) -> Result<(), String> {
    const OS_RE: &str = r"^([A-Za-z0-9_-]+)(?:\(([A-Za-z0-9_.%-]*)((?:\+[A-Za-z0-9_.%-]+)*)\))?$";
    const SPECIFIER_RE: &str = "^[A-Za-z0-9_.-]+$";
    let invalid = |detail: String| Err(format!("{detail}: invalid argument"));
    if spec.contains('*') {
        return invalid(format!("{}: wildcards not yet supported", opts::go_quote(spec)));
    }
    let parts: Vec<&str> = spec.splitn(4, '/').collect();
    let component = |s: &str, extra: &[u8]| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || extra.contains(&b));
    let os_ok = |part: &str| {
        let (os, options) = match part.find('(') {
            Some(i) => (&part[..i], Some(&part[i..])),
            None => (part, None),
        };
        component(os, b"")
            && options.is_none_or(|o| {
                let Some(inner) = o.strip_prefix('(').and_then(|o| o.strip_suffix(')')) else { return false };
                let mut pieces = inner.split('+');
                let version = pieces.next().unwrap_or("");
                (version.is_empty() || component(version, b".%")) && pieces.all(|f| component(f, b".%"))
            })
    };
    if !os_ok(parts[0]) {
        return invalid(format!("{} is an invalid OS component of {}: OSAndVersion specifier component must match {}", opts::go_quote(parts[0]), opts::go_quote(spec), opts::go_quote(OS_RE)));
    }
    for part in &parts[1..] {
        if !component(part, b".") {
            return invalid(format!("{} is an invalid component of {}: platform specifier component must match {}", opts::go_quote(part), opts::go_quote(spec), opts::go_quote(SPECIFIER_RE)));
        }
    }
    match parts.len() {
        1 => {
            let os = parts[0].split('(').next().unwrap_or("").to_lowercase();
            let os = if os == "macos" { "darwin".to_owned() } else { os };
            const KNOWN_OS: &[&str] = &["aix", "android", "darwin", "dragonfly", "freebsd", "hurd", "illumos", "ios", "js", "linux", "nacl", "netbsd", "openbsd", "plan9", "solaris", "windows", "zos"];
            const KNOWN_ARCH: &[&str] = &["386", "amd64", "amd64p32", "arm", "armbe", "arm64", "arm64be", "ppc64", "ppc64le", "loong64", "mips", "mipsle", "mips64", "mips64le", "mips64p32", "mips64p32le", "ppc", "riscv", "riscv64", "s390", "s390x", "sparc", "sparc64", "wasm"];
            let arch = match parts[0].to_lowercase().as_str() {
                "i386" => "386".to_owned(),
                "x86_64" | "x86-64" => "amd64".to_owned(),
                "aarch64" => "arm64".to_owned(),
                "armhf" | "armel" => "arm".to_owned(),
                other => other.to_owned(),
            };
            if KNOWN_OS.contains(&os.as_str()) || KNOWN_ARCH.contains(&arch.as_str()) {
                Ok(())
            } else {
                invalid(format!("{}: unknown operating system or architecture", opts::go_quote(spec)))
            }
        }
        2 | 3 => Ok(()),
        _ => invalid(format!("{}: cannot parse platform specifier", opts::go_quote(spec))),
    }
}

/// A blob a cross-repository push mounts first.
struct MountBlob {
    from: String,
    digest: String,
    os: String,
}

/// A manifest of another repository the push puts in the target's first.
struct MountManifest {
    reference: Named,
    manifest: ImageManifest,
}

fn push(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &PUSH, args)? else { return Ok(()) };
    let target = normalize(&parsed.args[0]).map_err(Failure::general)?;
    let store = Store::new(cli);
    let manifests = store.get_list(&target)?;
    if manifests.is_empty() {
        return Err(Failure::general(format!("{} not found", target.full())));
    }
    let (list, blobs, mounts) = push_request(&manifests, &target).map_err(Failure::general)?;
    let mut client = registry(cli, parsed.bool("insecure"));
    for blob in &blobs {
        match client.mount_blob(cli, &blob.from, &blob.digest, &target).map_err(Failure::general)? {
            Mounted::Mounted => {}
            Mounted::Created if blob.os == "windows" => {}
            Mounted::Created => return Err(Failure::general(format!("error mounting {}@{} to {}", blob.from, blob.digest, target.full()))),
        }
    }
    for mount in &mounts {
        let digest = client.put_manifest(cli, &mount.reference, mount.manifest.payload()).map_err(Failure::general)?;
        cli.out(&format!("Pushed ref {} with digest: {digest}\n", mount.reference.full()))?;
    }
    let digest = client.put_manifest(cli, &target, Ok((list.payload_media_type(), &list.canonical))).map_err(Failure::general)?;
    cli.out(&format!("{digest}\n"))?;
    if parsed.bool("purge") {
        store.remove(&target).map_err(Failure::general)?;
    }
    Ok(())
}

/// `buildPushRequest`: the list, and for each manifest of another
/// repository its blobs to mount and the manifest to put.
fn push_request(manifests: &[ImageManifest], target: &Named) -> Result<(ListDoc, Vec<MountBlob>, Vec<MountManifest>), String> {
    let mut entries = Vec::with_capacity(manifests.len());
    for image in manifests {
        if image.descriptor.platform.as_ref().is_none_or(|p| p.architecture.is_empty() || p.os.is_empty()) {
            return Err(format!("manifest {} must have an OS and Architecture to be pushed to a registry", image.reference_text()));
        }
        entries.push(manifest_descriptor(target, image)?);
    }
    let list = ListDoc::from_entries(entries);
    let mut blobs = Vec::new();
    let mut mounts = Vec::new();
    for image in manifests {
        let repo = image.reference.as_ref().map_or("", |r| r.path.as_str());
        if repo == target.path {
            continue;
        }
        let os = image.descriptor.platform.as_ref().map(|p| p.os.clone()).unwrap_or_default();
        for digest in image.blobs() {
            if !registry_client::reference_digest_ok(&digest) {
                return Err("invalid digest format".to_owned());
            }
            blobs.push(MountBlob { from: repo.to_owned(), digest, os: os.clone() });
        }
        mounts.push(put_manifest_request(image, target)?);
    }
    Ok((list, blobs, mounts))
}

/// `buildPutManifestRequest`: the manifest by digest in the target's
/// repository, with the bytes whose digest it has.
fn put_manifest_request(image: &ImageManifest, target: &Named) -> Result<MountManifest, String> {
    let digest = image.descriptor.digest.clone();
    if !registry_client::reference_digest_ok(&digest) {
        return Err("invalid digest format".to_owned());
    }
    let reference = Named { tag: None, digest: Some(digest.clone()), ..target.clone() };
    let mut manifest = image.clone();
    let rebuilt = |doc: &ImageDoc, indent: &str| if image.raw.is_empty() { value::indent(&compact_html(&doc.canonical), indent) } else { image.raw.clone() };
    let check = |bytes: &[u8]| {
        let actual = registry_client::digest_with(&digest, bytes);
        if actual == digest { Ok(()) } else { Err(format!("internal digest mismatch for {}: expected {digest}, got {actual}", image.reference_text())) }
    };
    if let Some(doc) = &image.schema2 {
        let bytes = rebuilt(doc, "   ");
        check(&bytes)?;
        manifest.schema2 = Some(registry_client::schema2_from_json(&bytes)?);
    } else if let Some(doc) = &image.oci {
        let bytes = rebuilt(doc, "  ");
        check(&bytes)?;
        manifest.oci = Some(registry_client::oci_from_json(&bytes)?);
    }
    Ok(MountManifest { reference, manifest })
}

fn rm(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &RM, args)? else { return Ok(()) };
    let store = Store::new(cli);
    let mut errors = Vec::new();
    for target in &parsed.args {
        let named = match normalize(target) {
            Ok(named) => named,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        if let Err(e) = store.get_list(&named) {
            errors.push(e.text());
            continue;
        }
        if let Err(e) = store.remove(&named) {
            errors.push(e);
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Failure::general(errors.join("\n"))) }
}

const INSPECT_HELP: &str = "Display an image manifest, or manifest list

EXPERIMENTAL:
  {program} manifest inspect is an experimental feature.
  Experimental features provide early access to product functionality. These
  features may change between releases without warning, or can be removed from a
  future release. Learn more about experimental features in our documentation:
  https://docs.docker.com/go/experimental/

Options:
      --insecure   Allow communication with an insecure registry
  -v, --verbose    Output additional info including layers and platform
";

const CREATE_HELP: &str = "Create a local manifest list for annotating and pushing to a registry

EXPERIMENTAL:
  {program} manifest create is an experimental feature.
  Experimental features provide early access to product functionality. These
  features may change between releases without warning, or can be removed from a
  future release. Learn more about experimental features in our documentation:
  https://docs.docker.com/go/experimental/

Options:
  -a, --amend      Amend an existing manifest list
      --insecure   Allow communication with an insecure registry
";

const ANNOTATE_HELP: &str = "Add additional information to a local image manifest

EXPERIMENTAL:
  {program} manifest annotate is an experimental feature.
  Experimental features provide early access to product functionality. These
  features may change between releases without warning, or can be removed from a
  future release. Learn more about experimental features in our documentation:
  https://docs.docker.com/go/experimental/

Options:
      --arch string           Set architecture
      --os string             Set operating system
      --os-features strings   Set operating system feature
      --os-version string     Set operating system version
      --variant string        Set architecture variant
";

const PUSH_HELP: &str = "Push a manifest list to a repository

EXPERIMENTAL:
  {program} manifest push is an experimental feature.
  Experimental features provide early access to product functionality. These
  features may change between releases without warning, or can be removed from a
  future release. Learn more about experimental features in our documentation:
  https://docs.docker.com/go/experimental/

Options:
      --insecure   Allow push to an insecure registry
  -p, --purge      Remove the local manifest list after push
";

const RM_HELP: &str = "Delete one or more manifest lists from local storage

EXPERIMENTAL:
  {program} manifest rm is an experimental feature.
  Experimental features provide early access to product functionality. These
  features may change between releases without warning, or can be removed from a
  future release. Learn more about experimental features in our documentation:
  https://docs.docker.com/go/experimental/
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotations_and_marshaled_manifests_escape_as_go_encodes() {
        assert_eq!(compact_html(br#"{ "a": "x<y>&z", "b" : [1, 2] }"#), br#"{"a":"x\u003cy\u003e\u0026z","b":[1,2]}"#.to_vec());
        assert_eq!(go_indent(b"{\"a\":1}\n", "\t"), b"{\n\t\"a\": 1\n}\n".to_vec(), "json.Indent keeps what follows the value");
    }

    #[test]
    fn platforms_format_and_check_as_containerd_does() {
        let p = Platform { os: "linux".into(), architecture: "arm64".into(), variant: "v8".into(), ..Platform::default() };
        assert_eq!(format_all(&p), "linux/arm64/v8");
        let p = Platform { os: "windows".into(), architecture: "amd64".into(), os_version: "10.0".into(), os_features: vec!["b".into(), "a+x".into(), "b".into()], ..Platform::default() };
        assert_eq!(format_all(&p), "windows(10.0+a%2Bx+b)/amd64");
        assert!(check_platform("windows(10.0+a%2Bx+b)/amd64").is_ok());
        assert_eq!(check_platform("linux/a b").unwrap_err(), r#""a b" is an invalid component of "linux/a b": platform specifier component must match "^[A-Za-z0-9_.-]+$": invalid argument"#);
        assert_eq!(check_platform("a/b/c/d").unwrap_err(), r#""a/b/c/d": cannot parse platform specifier: invalid argument"#);
        assert_eq!(path_join(&["linux", ".", ""]), "linux");
    }

    #[test]
    fn stored_files_keep_the_manifest_bytes_they_hold() {
        let stored = br#"{"Ref":"localhost:5000/a/b:1","Descriptor":{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:00","size":2},"Raw":"e30=","OCIManifest":{"schemaVersion":2,"config":{"digest":"sha256:01"},"layers":[]}}"#;
        let m = decode_stored(stored, Path::new("/x")).unwrap();
        assert_eq!(m.raw, b"{}");
        assert_eq!(m.oci.unwrap().canonical, br#"{"schemaVersion":2,"config":{"digest":"sha256:01"},"layers":[]}"#.to_vec());
        assert_eq!(decode_stored(br#"{"Ref":"alpine"}"#, Path::new("/x")).unwrap_err(), "repository name must be canonical");
        assert!(decode_stored(br#"{"Ref":"localhost:5000/a/b:1","Unknown":[1,{}]}"#, Path::new("/x")).is_ok(), "fields Docker does not know are ignored");
        assert!(decode_stored(br#"{"Ref":"localhost:5000/a/b:1""#, Path::new("/x")).is_err(), "a cut file is an error");
    }

    #[test]
    fn files_older_clients_wrote_get_their_descriptor_from_the_payload() {
        let manifest = r#"{"schemaVersion":2,"mediaType":"application/vnd.docker.distribution.manifest.v2+json","config":{"digest":"sha256:01"},"layers":[]}"#;
        let digest = registry_client::digest_of(manifest.as_bytes());
        let old = format!(r#"{{"Ref":"localhost:5000/a/b:1","SchemaV2Manifest":{manifest},"Digest":"{digest}","Platform":{{"architecture":"arm64","os":"linux","variant":"v8"}}}}"#);
        let m = decode_stored(old.as_bytes(), Path::new("/x")).unwrap();
        assert_eq!((m.descriptor.digest.as_str(), m.descriptor.size, m.descriptor.media_type.as_str()), (digest.as_str(), manifest.len() as i64, registry_client::DOCKER_MANIFEST));
        assert_eq!(m.descriptor.platform.map(|p| (p.architecture, p.variant)), Some(("arm64".to_owned(), "v8".to_owned())));
        let wrong = old.replace(&digest, &registry_client::digest_of(b"other"));
        let e = decode_stored(wrong.as_bytes(), Path::new("/m/f")).unwrap_err();
        assert!(e.starts_with("invalid manifest file /m/f: image manifest digest mismatch ("), "{e}");
    }
}
