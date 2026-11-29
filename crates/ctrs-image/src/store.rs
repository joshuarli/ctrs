//! Content-addressed blob store and the image index on the host.
//!
//! Layout under the data directory:
//!
//! ```text
//! blobs/sha256/<hex>     compressed layers, configs, and the manifests and indexes of
//!                        image roots, exactly as the registry or BuildKit served them
//! images.json            the image index
//! tmp/                   in-flight downloads, renamed into blobs/ once verified
//! ```

use std::collections::BTreeSet;
use std::fs::{self, File};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The most an image config may be: real ones are a few KB.
pub const MAX_CONFIG: u64 = 16 << 20;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::reference::Reference;
use crate::registry::Platform;

/// How BuildKit marks an index entry that attests another.
const ATTESTATION: &str = "attestation-manifest";
pub(crate) const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub(crate) const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Layer {
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

/// What a container needs from the image config to start.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunConfig {
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub entrypoint: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub working_dir: String,
    #[serde(default)]
    pub user: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Image {
    /// Short reference, e.g. `alpine:latest`.
    pub name: String,
    /// Digest of the platform manifest.
    pub digest: String,
    /// Digest of the multi-arch index the manifest was picked from, when the
    /// registry served one. Docker lists it in RepoDigests, and a pull by
    /// that digest must find the image by it.
    #[serde(default)]
    pub index_digest: Option<String>,
    pub config_digest: String,
    pub layers: Vec<Layer>,
    /// Compressed size of all layers, which is what `docker images` reports too.
    pub size: u64,
    pub platform: String,
    /// When the image was built, as written in its config (RFC 3339).
    #[serde(default)]
    pub created: String,
    /// Unix seconds when this image was pulled.
    pub pulled_at: u64,
    pub config: RunConfig,
    /// The index or manifest this image was stored from, kept in the store
    /// as it came: push and save replay it, `--platform` finds another of
    /// its platforms, and the build mirror serves it. A build or a
    /// `docker load` keeps every platform and attestation it names; a pull
    /// keeps the registry's root with only the pulled platform's content.
    /// None for images recorded without one (commits, older pulls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

impl Image {
    /// The repository part of `name`: `alpine`, `ghcr.io/o/r`.
    pub fn repo(&self) -> &str {
        if let Some((repo, _)) = self.name.split_once('@') {
            return repo;
        }
        match self.name.rsplit_once(':') {
            Some((repo, tag)) if !tag.contains('/') => repo,
            _ => &self.name,
        }
    }

    /// `repo@digest` as Docker shows it, by the index's digest if there was one.
    /// None for an image with no manifest of its own (loaded, committed, tagged
    /// for another repository): its digest is its config's, which a manifest's
    /// can never be, as the manifest holds it. None for an untagged image,
    /// which has no repository.
    pub fn repo_digest(&self) -> Option<String> {
        let d = self.index_digest.as_deref().unwrap_or(&self.digest);
        (d != self.config_digest && !self.is_dangling()).then(|| format!("{}@{d}", self.repo()))
    }

    /// True for an image no name holds, Docker's dangling `<none>:<none>`:
    /// a record named by its id, as a build, load, commit or import without
    /// a name leaves one, and as an image stays when its last name moves.
    pub fn is_dangling(&self) -> bool {
        self.name.starts_with("sha256:")
    }

    /// This image with no name, known by its id. Its manifest, index and
    /// root digests stay, so the ids a client was shown still find it.
    pub fn untagged(&self) -> Image {
        Image { name: self.config_digest.clone(), ..self.clone() }
    }

    /// True if `other` is this image under another name: the same root, as
    /// Docker's containerd store compares an image's target, or the same
    /// config, ctrs's image id, when either was recorded without a root.
    /// Two platforms of one pulled index are one image.
    pub fn same_image(&self, other: &Image) -> bool {
        match (&self.root, &other.root) {
            (Some(a), Some(b)) => a == b,
            _ => self.config_digest == other.config_digest,
        }
    }

    /// This image under another name (`docker tag`). Its registry digests
    /// belong to its repository: in another one it has none until a push.
    pub fn tagged(&self, name: String) -> Image {
        let mut i = Image { name, ..self.clone() };
        if i.repo() != self.repo() {
            i.digest = self.config_digest.clone();
            i.index_digest = None;
        }
        i
    }

    /// True if `r` names this image: its name, or a digest of its repository
    /// that is the image's manifest or the index it came from.
    pub fn matches(&self, r: &Reference) -> bool {
        if !r.is_digest() {
            return self.name == r.short();
        }
        let same_repo = Reference::parse(&self.name).is_ok_and(|n| n.registry == r.registry && n.repository == r.repository);
        same_repo && (self.digest == r.reference || self.index_digest.as_deref() == Some(r.reference.as_str()))
    }
}

/// What becomes of the image a name held when [`Store::name_image`] moves
/// the name to another image and no other name holds the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Previous {
    /// It stays untagged, `<none>:<none>`, as Docker keeps it after a tag,
    /// a pull, a load, an import, a commit or a classic-builder build.
    Dangles,
    /// Its record goes and its blobs stay, as BuildKit's image exporter
    /// forgets it when it names a build's result.
    Forgotten,
}

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Serializes the image index's read-modify-write across the engine's
/// threads: two pulls finishing together, or a pull and a tag, would
/// otherwise each read the same base list and the last rename would drop
/// the other's image. The blobs are safe regardless (digest-verified,
/// atomic rename); the index is the shared mutable part. The cross-engine
/// case is the data root's flock (see the daemon).
static INDEX_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);

/// The filesystem-safe hexadecimal part of a SHA-256 digest.
pub fn digest_hex(digest: &str) -> io::Result<&str> {
    let h = digest.strip_prefix("sha256:").unwrap_or_default();
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid sha256 digest {digest:?}")));
    }
    Ok(h)
}

impl Store {
    /// The per-user data directory: `~/.local/share/ctrs/data`. `CTRS_DATA_DIR`
    /// overrides it. The root is made private on open (0700).
    pub fn default_root() -> io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("CTRS_DATA_DIR") {
            return Ok(PathBuf::from(dir));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| io::Error::other("HOME is not set"))?;
        Ok(home.join(".local/share/ctrs").join("data"))
    }

    pub fn open(root: impl Into<PathBuf>) -> io::Result<Store> {
        let root = root.into();
        fs::create_dir_all(root.join("blobs/sha256"))?;
        fs::create_dir_all(root.join("tmp"))?;
        #[cfg(unix)]
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        Ok(Store { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// An image config, read whole for parsing. Configs are small JSON; a
    /// registry could serve a huge blob under that name, so anything over
    /// `MAX_CONFIG` is refused rather than loaded into memory.
    pub fn read_config(&self, digest: &str) -> std::io::Result<Vec<u8>> {
        let path = self.blob_path(digest)?;
        let len = std::fs::metadata(&path)?.len();
        if len > MAX_CONFIG {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("image config {digest} is {len} bytes; the limit is {MAX_CONFIG}")));
        }
        std::fs::read(path)
    }

    /// A manifest or index kept in the store, parsed, bounded as a config is.
    pub(crate) fn read_manifest(&self, digest: &str) -> io::Result<Value> {
        let path = self.blob_path(digest)?;
        let len = fs::metadata(&path)?.len();
        if len > MAX_CONFIG {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("manifest {digest} is {len} bytes; the limit is {MAX_CONFIG}")));
        }
        serde_json::from_slice(&fs::read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("manifest {digest}: {e}")))
    }

    /// Every blob `root` reaches: itself, each manifest an index lists
    /// (attestations and nested indexes too), and each manifest's config
    /// and layers. A manifest the store does not have ends its branch.
    pub(crate) fn root_blobs(&self, root: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::from([root.to_owned()]);
        for (digest, m) in self.root_manifests(root) {
            out.insert(digest);
            out.extend(m["manifests"].as_array().into_iter().flatten().filter_map(|c| c["digest"].as_str()).map(str::to_owned));
            out.extend(std::iter::once(&m["config"]).chain(m["layers"].as_array().into_iter().flatten()).filter_map(|b| b["digest"].as_str()).map(str::to_owned));
        }
        out
    }

    /// The manifests and indexes `root` reaches that the store has, parsed.
    fn root_manifests(&self, root: &str) -> Vec<(String, Value)> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut todo = vec![root.to_owned()];
        while let Some(digest) = todo.pop() {
            if !seen.insert(digest.clone()) {
                continue;
            }
            let Ok(m) = self.read_manifest(&digest) else { continue };
            todo.extend(m["manifests"].as_array().into_iter().flatten().filter_map(|c| c["digest"].as_str()).map(str::to_owned));
            out.push((digest, m));
        }
        out
    }

    /// The blobs an image record keeps: its config, its layers, and all
    /// its root reaches.
    pub fn blobs_of(&self, image: &Image) -> BTreeSet<String> {
        let mut out = image.root.as_deref().map(|r| self.root_blobs(r)).unwrap_or_default();
        out.insert(image.config_digest.clone());
        out.extend(image.layers.iter().map(|l| l.digest.clone()));
        out
    }

    /// The record for root `root`, under `name`: the root itself if it is
    /// a manifest, or the manifest an index lists for this machine's
    /// platform, else its first platform. Err if that manifest's config or
    /// layers are not in the store.
    pub(crate) fn root_image(&self, name: String, root: &str) -> io::Result<Image> {
        let m = self.read_manifest(root)?;
        if m["manifests"].is_null() {
            return self.manifest_image(name, root, root)?.ok_or_else(|| missing_content(root));
        }
        let host = Platform::host_linux();
        let entry = platform_entry(&m, &host).or_else(|| image_entries(&m).next()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("index {root} lists no image")))?;
        let manifest = entry["digest"].as_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("index {root}: an entry without a digest")))?;
        self.manifest_image(name, root, manifest)?.ok_or_else(|| missing_content(manifest))
    }

    /// `image` for another platform its root lists: the record for that
    /// platform's manifest, if its config and layers are in the store.
    pub fn platform_image(&self, image: &Image, platform: &Platform) -> io::Result<Option<Image>> {
        let Some(root) = image.root.as_deref() else { return Ok(None) };
        let index = self.read_manifest(root)?;
        let Some(manifest) = platform_entry(&index, platform).and_then(|e| e["digest"].as_str()) else { return Ok(None) };
        self.manifest_image(image.name.clone(), root, manifest)
    }

    /// The image whose config is `config_digest`: a record, or the record
    /// for a manifest in a record's root, which `--platform` makes
    /// containers from.
    pub fn config_image(&self, config_digest: &str) -> io::Result<Option<Image>> {
        let images = self.images()?;
        if let Some(i) = images.iter().find(|i| i.config_digest == config_digest) {
            return Ok(Some(i.clone()));
        }
        for i in &images {
            let Some(root) = i.root.as_deref() else { continue };
            for (digest, m) in self.root_manifests(root) {
                if m["config"]["digest"].as_str() == Some(config_digest)
                    && let Some(found) = self.manifest_image(i.name.clone(), root, &digest)?
                {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    /// `digest` as stored, and its media type, if it is `root` or a
    /// manifest or index `root` reaches that the store has.
    pub fn root_manifest(&self, root: &str, digest: &str) -> Option<(Vec<u8>, String)> {
        let (_, m) = self.root_manifests(root).into_iter().find(|(d, _)| d == digest)?;
        Some((fs::read(self.blob_path(digest).ok()?).ok()?, media_type(&m, None)))
    }

    /// Every layer of every manifest `root` reaches, with its media type.
    pub fn root_layers(&self, root: &str) -> Vec<Layer> {
        self.root_manifests(root).iter().flat_map(|(_, m)| m["layers"].as_array().into_iter().flatten().filter_map(layer_of)).collect()
    }

    /// The record for one manifest of `root`, or None if the manifest, its
    /// config or a layer is not in the store.
    fn manifest_image(&self, name: String, root: &str, manifest: &str) -> io::Result<Option<Image>> {
        if !self.blob_path(manifest)?.is_file() {
            return Ok(None);
        }
        let m = self.read_manifest(manifest)?;
        let config_digest = m["config"]["digest"].as_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("manifest {manifest} has no config")))?;
        let entries = m["layers"].as_array().map(Vec::as_slice).unwrap_or_default();
        let layers: Vec<Layer> = entries.iter().filter_map(layer_of).collect();
        if layers.len() != entries.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("manifest {manifest}: a layer without digest and size")));
        }
        if !self.blob_path(config_digest)?.is_file() || !layers.iter().all(|l| self.has_blob(&l.digest, l.size)) {
            return Ok(None);
        }
        let config: Value = serde_json::from_slice(&self.read_config(config_digest)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("image config: {e}")))?;
        let mut image = crate::archive::from_config(name, config_digest, &config, layers)?;
        image.digest = manifest.to_owned();
        image.index_digest = (manifest != root).then(|| root.to_owned());
        image.root = Some(root.to_owned());
        Ok(Some(image))
    }

    /// The registry identity of an image whose root is `root`: the manifest
    /// for `config_digest` and the index that lists it, or the root alone
    /// when it is a manifest.
    pub(crate) fn root_identity(&self, root: &str, config_digest: &str) -> (String, Option<String>) {
        let Some(entries) = self.read_manifest(root).ok().and_then(|m| m["manifests"].as_array().cloned()) else { return (root.to_owned(), None) };
        let manifest = entries.iter().filter_map(|e| e["digest"].as_str()).find(|d| self.read_manifest(d).is_ok_and(|m| m["config"]["digest"].as_str() == Some(config_digest)));
        (manifest.unwrap_or(root).to_owned(), Some(root.to_owned()))
    }

    pub fn blob_path(&self, digest: &str) -> io::Result<PathBuf> {
        Ok(self.root.join("blobs/sha256").join(digest_hex(digest)?))
    }

    /// True if the blob is present with the expected size. Blobs are only
    /// renamed into place after their digest was verified, so presence is proof.
    pub fn has_blob(&self, digest: &str, size: u64) -> bool {
        self.blob_path(digest).is_ok_and(|p| fs::metadata(p).is_ok_and(|m| m.len() == size))
    }

    pub fn blob_writer(&self, digest: &str) -> io::Result<BlobWriter> {
        let tmp = self.root.join("tmp").join(format!("{}.{}.{}", digest_hex(digest)?, std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        Ok(BlobWriter {
            file: File::create(&tmp)?,
            hasher: Sha256::new(),
            tmp,
            dest: self.blob_path(digest)?,
            expected: digest.to_owned(),
            written: 0,
        })
    }

    /// A writer for a blob whose digest is not known yet (`docker load`):
    /// it is named after what was written once `finish` is called.
    pub fn ingest(&self) -> io::Result<Ingest> {
        let tmp = self.root.join("tmp").join(format!("ingest.{}.{}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        Ok(Ingest { file: File::create(&tmp)?, hasher: Sha256::new(), tmp, root: self.root.clone(), written: 0 })
    }

    pub fn images(&self) -> io::Result<Vec<Image>> {
        match fs::read(self.root.join("images.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    pub fn find(&self, name: &str) -> io::Result<Option<Image>> {
        let r = Reference::parse(name).ok();
        Ok(self.images()?.into_iter().find(|i| i.name == name || i.digest == name || r.as_ref().is_some_and(|r| i.matches(r))))
    }

    /// Adds `image` under its name, as Docker names an image: the image the
    /// name held stays dangling if no other name holds it.
    pub fn put_image(&self, image: Image) -> io::Result<()> {
        self.name_image(image, Previous::Dangles)
    }

    /// Adds `image` under its name, replacing the record the name had;
    /// `previous` says what becomes of that image if no other name holds
    /// it. A dangling record of `image` goes, as the name now holds it.
    pub fn name_image(&self, image: Image, previous: Previous) -> io::Result<()> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut images = self.images()?;
        let held = images.iter().position(|i| i.name == image.name).map(|p| images.remove(p));
        if !image.is_dangling() {
            images.retain(|i| !(i.is_dangling() && i.same_image(&image)));
        }
        if let Some(old) = held.filter(|old| previous == Previous::Dangles && !old.is_dangling() && !old.same_image(&image)) {
            keep_unnamed(&mut images, &old);
        }
        images.push(image);
        self.write_index(&images)
    }

    /// Adds `image`, replacing the record with its name and no other: for
    /// records that name nothing a client asked for, the build mirror's,
    /// which hold a build's blobs until the build names its result.
    pub fn put_record(&self, image: Image) -> io::Result<()> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut images = self.images()?;
        images.retain(|i| i.name != image.name);
        images.push(image);
        self.write_index(&images)
    }

    /// Removes the name `name` and keeps its image dangling if no other name
    /// holds it, as `docker rmi --force` does to an image a container uses.
    /// Frees no blob.
    pub fn untag_image(&self, name: &str) -> io::Result<Option<Image>> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut images = self.images()?;
        let Some(pos) = images.iter().position(|i| i.name == name) else { return Ok(None) };
        let removed = images.remove(pos);
        if !removed.is_dangling() {
            keep_unnamed(&mut images, &removed);
        }
        self.write_index(&images)?;
        Ok(Some(removed))
    }

    /// Records the manifest a push of `name` left in its registry, so
    /// RepoDigests names what the registry has, as Docker's does: deploy tools
    /// pin to it. Every tag of the image in that repository gets it, as there.
    /// Not if `name` became another image during the push. A push of an
    /// image's root leaves the root, and its manifest is the one in it.
    pub fn set_pushed(&self, name: &str, config_digest: &str, digest: &str) -> io::Result<()> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut images = self.images()?;
        let Some(repo) = images.iter().find(|i| i.name == name && i.config_digest == config_digest).map(|i| i.repo().to_owned()) else { return Ok(()) };
        for i in images.iter_mut().filter(|i| i.config_digest == config_digest && i.repo() == repo) {
            (i.digest, i.index_digest) = if i.root.as_deref() == Some(digest) { self.root_identity(digest, config_digest) } else { (digest.to_owned(), None) };
        }
        self.write_index(&images)
    }

    /// Removes the image and deletes blobs no remaining image uses.
    pub fn remove_image(&self, name: &str) -> io::Result<Option<Image>> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut images = self.images()?;
        let Some(pos) = images.iter().position(|i| i.name == name) else { return Ok(None) };
        let removed = images.remove(pos);
        self.write_index(&images)?;
        let in_use: BTreeSet<String> = images.iter().flat_map(|i| self.blobs_of(i)).collect();
        for d in self.blobs_of(&removed).difference(&in_use) {
            if let Ok(path) = self.blob_path(d) {
                let _ = fs::remove_file(path);
            }
        }
        Ok(Some(removed))
    }

    fn write_index(&self, images: &[Image]) -> io::Result<()> {
        let tmp = self.root.join("tmp/images.json");
        let bytes = serde_json::to_vec_pretty(images).map_err(io::Error::other)?;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, self.root.join("images.json"))?;
        fs::File::open(&self.root)?.sync_all()
    }
}

/// Keeps `image`, whose name has gone from `images`, as a dangling record
/// unless another record is the same image. A dangling record with its id
/// is replaced: ctrs knows one image per id.
fn keep_unnamed(images: &mut Vec<Image>, image: &Image) {
    if images.iter().any(|i| i.same_image(image)) {
        return;
    }
    let dangling = image.untagged();
    images.retain(|i| i.name != dangling.name);
    images.push(dangling);
}

/// A manifest's or index's media type: its own, else the one its index
/// lists, else the OCI type its shape implies.
pub(crate) fn media_type(m: &Value, listed_as: Option<&str>) -> String {
    m["mediaType"].as_str().or(listed_as).map(str::to_owned).unwrap_or_else(|| if m["manifests"].is_array() { OCI_INDEX } else { OCI_MANIFEST }.to_owned())
}

/// The entries of an index that are images, not attestations.
pub(crate) fn image_entries(index: &Value) -> impl Iterator<Item = &Value> {
    index["manifests"].as_array().into_iter().flatten().filter(|m| m["annotations"]["vnd.docker.reference.type"].as_str() != Some(ATTESTATION))
}

/// The image entry of an index for `platform`, by OS and architecture.
fn platform_entry<'a>(index: &'a Value, platform: &Platform) -> Option<&'a Value> {
    image_entries(index).find(|m| m["platform"]["os"].as_str() == Some(platform.os.as_str()) && m["platform"]["architecture"].as_str() == Some(platform.architecture.as_str()))
}

fn layer_of(l: &Value) -> Option<Layer> {
    Some(Layer { digest: l["digest"].as_str()?.to_owned(), size: l["size"].as_u64()?, media_type: l["mediaType"].as_str().unwrap_or_default().to_owned() })
}

fn missing_content(digest: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the content of {digest} is missing: its config or a layer is not here"))
}

/// Writes a blob to a temporary file, hashing as it goes, and only moves it
/// into the store if the digest matches.
#[derive(Debug)]
pub struct BlobWriter {
    file: File,
    hasher: Sha256,
    tmp: PathBuf,
    dest: PathBuf,
    expected: String,
    written: u64,
}

impl Write for BlobWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl BlobWriter {
    /// Verifies the digest and publishes the blob. Returns bytes written.
    pub fn finish(mut self) -> io::Result<u64> {
        let actual = format!("sha256:{}", hex(&std::mem::take(&mut self.hasher).finalize()));
        if actual != self.expected {
            let _ = fs::remove_file(&self.tmp);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("digest mismatch: expected {}, got {actual}", self.expected),
            ));
        }
        self.file.sync_all()?;
        fs::rename(&self.tmp, &self.dest)?;
        Ok(self.written)
    }
}

impl Drop for BlobWriter {
    fn drop(&mut self) {
        // A writer dropped without finish() leaves no partial blob behind.
        // After a successful finish() the tmp path no longer exists.
        let _ = fs::remove_file(&self.tmp);
    }
}

/// See [`Store::ingest`].
#[derive(Debug)]
pub struct Ingest {
    file: File,
    hasher: Sha256,
    tmp: PathBuf,
    root: PathBuf,
    written: u64,
}

impl Write for Ingest {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Ingest {
    /// Publishes the blob under its digest. Returns (digest, size).
    pub fn finish(mut self) -> io::Result<(String, u64)> {
        let hex = hex(&std::mem::take(&mut self.hasher).finalize());
        self.file.sync_all()?;
        fs::rename(&self.tmp, self.root.join("blobs/sha256").join(&hex))?;
        Ok((format!("sha256:{hex}"), self.written))
    }
}

impl Drop for Ingest {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(bytes)))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_paths_instead_of_digests() {
        let root = std::env::temp_dir().join(format!("ctrs-store-path-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let outside = root.with_extension("outside");
        fs::write(&outside, b"do not touch").unwrap();
        let path = outside.to_string_lossy().into_owned();
        assert!(store.blob_path(&path).is_err());
        assert!(store.blob_path("sha256:../outside").is_err());
        assert!(!store.has_blob(&path, 12));
        assert!(store.blob_writer(&path).is_err());
        assert!(store.read_config(&path).is_err());

        let image = Image {
            name: "malicious:latest".into(),
            digest: "sha256:manifest".into(),
            index_digest: None,
            config_digest: path.clone(),
            layers: vec![Layer { digest: path, size: 12, media_type: "application/vnd.oci.image.layer.v1.tar".into() }],
            size: 12,
            platform: "linux/amd64".into(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: None,
        };
        store.put_image(image).unwrap();
        store.remove_image("malicious:latest").unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"do not touch");
        fs::remove_dir_all(&root).unwrap();
        fs::remove_file(&outside).unwrap();
    }

    #[test]
    fn finds_a_pull_by_index_digest_by_either_digest() {
        let root = std::env::temp_dir().join(format!("ctrs-store-index-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let (index, manifest) = (format!("sha256:{}", "1".repeat(64)), format!("sha256:{}", "2".repeat(64)));
        let image = Image {
            name: format!("kindest/node@{index}"),
            digest: manifest.clone(),
            index_digest: Some(index.clone()),
            config_digest: format!("sha256:{}", "3".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: None,
        };
        assert_eq!(image.repo(), "kindest/node");
        assert_eq!(image.repo_digest(), Some(format!("kindest/node@{index}")));
        store.put_image(image).unwrap();
        for name in [format!("kindest/node@{index}"), format!("kindest/node:v1.37.0@{index}"), format!("kindest/node@{manifest}"), manifest.clone()] {
            assert!(store.find(&name).unwrap().is_some(), "{name}");
        }
        assert!(store.find(&format!("other/node@{index}")).unwrap().is_none());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_push_leaves_the_registry_manifest_in_repo_digests() {
        let root = std::env::temp_dir().join(format!("ctrs-store-push-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let d = |c: &str| format!("sha256:{}", c.repeat(64));
        let image = |name: &str, config: &str, index: Option<String>| Image {
            name: name.into(),
            digest: d(config),
            index_digest: index,
            config_digest: d(config),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: None,
        };
        // Loaded here: no manifest, so no RepoDigest, as with Docker.
        store.put_image(image("localhost:5000/built:1", "1", None)).unwrap();
        // The same image's other tags: one in its repository, one in another registry.
        store.put_image(image("localhost:5000/built:latest", "1", None)).unwrap();
        store.put_image(image("localhost:5001/built:1", "1", None)).unwrap();
        // Pulled: alpine's index. Tagged in its repository it keeps that; in
        // another it has none there, rather than a digest that one lacks.
        let pulled = Image { digest: d("8"), ..image("alpine:latest", "2", Some(d("9"))) };
        assert_eq!(pulled.tagged("alpine:old".into()).repo_digest(), Some(format!("alpine@{}", d("9"))));
        store.put_image(pulled.tagged("localhost:5000/tagged:1".into())).unwrap();
        store.put_image(image("localhost:5000/other:1", "3", None)).unwrap();
        let repo_digest = |n: &str| store.find(n).unwrap().unwrap().repo_digest();
        for n in ["localhost:5000/built:1", "localhost:5000/tagged:1", "localhost:5000/other:1"] {
            assert_eq!(repo_digest(n), None, "{n}");
        }
        store.set_pushed("localhost:5000/built:1", &d("1"), &d("a")).unwrap();
        store.set_pushed("localhost:5000/tagged:1", &d("2"), &d("b")).unwrap();
        // The name now another image: that one keeps its own.
        store.set_pushed("localhost:5000/other:1", &d("4"), &d("c")).unwrap();
        assert_eq!(repo_digest("localhost:5000/built:1"), Some(format!("localhost:5000/built@{}", d("a"))));
        // Pushing one tag gives the repository's other tags of it the digest; elsewhere it has none.
        assert_eq!(repo_digest("localhost:5000/built:latest"), Some(format!("localhost:5000/built@{}", d("a"))));
        assert_eq!(repo_digest("localhost:5001/built:1"), None);
        assert_eq!(repo_digest("localhost:5000/tagged:1"), Some(format!("localhost:5000/tagged@{}", d("b"))));
        assert_eq!(repo_digest("localhost:5000/other:1"), None);
        // And a pull by the pushed digest finds the image here.
        assert!(store.find(&format!("localhost:5000/built@{}", d("a"))).unwrap().is_some());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_untagged_build_has_no_repo_digest() {
        let d = |c: &str| format!("sha256:{}", c.repeat(64));
        let built = |name: String| Image {
            name,
            digest: d("a"),
            index_digest: Some(d("b")),
            config_digest: d("c"),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: None,
        };
        assert_eq!(built(d("c")).repo_digest(), None);
        assert_eq!(built("app:latest".into()).repo_digest(), Some(format!("app@{}", d("b"))));
    }

    #[test]
    fn repo_strips_a_tag_but_not_a_port() {
        let named = |name: &str| Image {
            name: name.into(),
            digest: String::new(),
            index_digest: None,
            config_digest: String::new(),
            layers: Vec::new(),
            size: 0,
            platform: String::new(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: None,
        };
        assert_eq!(named("alpine:latest").repo(), "alpine");
        assert_eq!(named("localhost:5000/app:1").repo(), "localhost:5000/app");
        assert_eq!(named("localhost:5000/app").repo(), "localhost:5000/app");
        assert_eq!(named(&format!("kindest/node@sha256:{}", "a".repeat(64))).repo(), "kindest/node");
    }

    #[test]
    fn a_root_keeps_its_blobs_through_tags_until_the_last_name_goes() {
        let root = std::env::temp_dir().join(format!("ctrs-store-root-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let put = |bytes: &[u8]| {
            let mut w = store.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let mut layers = Vec::new();
        let mut entries = Vec::new();
        for arch in ["arm64", "amd64"] {
            let (config, config_size) = put(&serde_json::to_vec(&serde_json::json!({"os": "linux", "architecture": arch, "config": {}})).unwrap());
            let (layer, layer_size) = put(format!("layer-{arch}").as_bytes());
            layers.push(Layer { digest: layer.clone(), size: layer_size, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() });
            let (m, m_size) = put(&serde_json::to_vec(&serde_json::json!({"schemaVersion": 2, "config": {"digest": config, "size": config_size}, "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer, "size": layer_size}]})).unwrap());
            entries.push(serde_json::json!({"digest": m, "size": m_size, "platform": {"os": "linux", "architecture": arch}}));
        }
        let (index, _) = put(&serde_json::to_vec(&serde_json::json!({"schemaVersion": 2, "manifests": entries})).unwrap());
        let built = store.root_image("app:latest".into(), &index).unwrap();
        assert_eq!(built.root.as_deref(), Some(index.as_str()));
        store.put_image(built.clone()).unwrap();
        store.put_image(built.tagged("localhost:5000/app:v1".into())).unwrap();
        let (config, _) = put(b"{\"os\":\"linux\",\"architecture\":\"arm64\",\"config\":{}}");
        store.put_image(Image { name: "other:latest".into(), digest: config.clone(), index_digest: None, config_digest: config, layers: vec![layers[0].clone()], size: 0, platform: "linux/arm64".into(), created: String::new(), pulled_at: 0, config: RunConfig::default(), root: None }).unwrap();
        let present = |d: &str| store.blob_path(d).unwrap().is_file();

        store.remove_image("app:latest").unwrap();
        assert!(store.root_blobs(&index).iter().all(|d| present(d)), "the tag in another repository keeps the root");
        let tagged = store.find("localhost:5000/app:v1").unwrap().unwrap();
        assert_eq!((tagged.root.as_deref(), tagged.repo_digest()), (Some(index.as_str()), None));
        store.set_pushed("localhost:5000/app:v1", &tagged.config_digest, &index).unwrap();
        let pushed = store.find("localhost:5000/app:v1").unwrap().unwrap();
        assert_eq!((pushed.digest.as_str(), pushed.repo_digest()), (built.digest.as_str(), Some(format!("localhost:5000/app@{index}"))));

        store.remove_image("localhost:5000/app:v1").unwrap();
        assert!(!present(&index) && !present(&layers[1].digest), "the last name frees the root");
        assert!(present(&layers[0].digest), "a layer another image uses stays");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A record whose config and one layer are blobs in `store`, made from
    /// `content`: an image of its own, as a commit makes one.
    fn image_of(store: &Store, name: &str, content: &str) -> Image {
        let put = |bytes: &[u8]| {
            let mut w = store.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (layer, size) = put(format!("layer-{content}").as_bytes());
        let (config, _) = put(&serde_json::to_vec(&serde_json::json!({"os": "linux", "architecture": "arm64", "config": {}, "comment": content})).unwrap());
        let layers = vec![Layer { digest: layer, size, media_type: "application/vnd.oci.image.layer.v1.tar".into() }];
        Image { name: name.into(), digest: config.clone(), index_digest: None, config_digest: config, layers, size, platform: "linux/arm64".into(), created: String::new(), pulled_at: 0, config: RunConfig::default(), root: None }
    }

    fn names(store: &Store) -> Vec<String> {
        let mut n: Vec<String> = store.images().unwrap().into_iter().map(|i| i.name).collect();
        n.sort();
        n
    }

    #[test]
    fn a_name_moved_to_another_image_leaves_the_old_one_dangling() {
        let root = std::env::temp_dir().join(format!("ctrs-store-dangling-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let (old, new) = (image_of(&store, "app:v1", "old"), image_of(&store, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(new.clone()).unwrap();
        let dangling = store.find(&old.config_digest).unwrap().expect("the old image stays, by its id");
        assert!(dangling.is_dangling());
        assert_eq!(dangling.name, old.config_digest, "untagged, known by its id");
        assert_eq!(dangling.repo_digest(), None);
        assert_eq!((dangling.config_digest.as_str(), &dangling.layers), (old.config_digest.as_str(), &old.layers));
        assert_eq!(names(&store), ["app:v1".to_owned(), old.config_digest.clone()]);
        assert!(store.blobs_of(&old).iter().all(|d| store.blob_path(d).unwrap().is_file()), "its blobs stay with it");

        store.remove_image(&dangling.name).unwrap();
        assert!(!store.blob_path(&old.config_digest).unwrap().is_file(), "removing it frees its blobs");
        assert!(store.blobs_of(&new).iter().all(|d| store.blob_path(d).unwrap().is_file()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_image_that_keeps_a_name_or_its_root_does_not_dangle() {
        let root = std::env::temp_dir().join(format!("ctrs-store-named-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let (old, new) = (image_of(&store, "app:v1", "old"), image_of(&store, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(old.tagged("app:keep".into())).unwrap();
        store.put_image(new.clone()).unwrap();
        assert_eq!(names(&store), ["app:keep", "app:v1"], "another name keeps the old image");

        // Another platform of the same index, as a pull of each records: the
        // same image under its name, not a dangling one.
        let index = format!("sha256:{}", "1".repeat(64));
        let (amd64, arm64) = (image_of(&store, "alpine:3.21", "amd64"), image_of(&store, "alpine:3.21", "arm64"));
        store.put_image(Image { root: Some(index.clone()), ..amd64 }).unwrap();
        store.put_image(Image { root: Some(index.clone()), ..arm64.clone() }).unwrap();
        assert_eq!(names(&store), ["alpine:3.21", "app:keep", "app:v1"]);

        // The same image put again under its name changes nothing.
        store.put_image(new).unwrap();
        assert_eq!(names(&store), ["alpine:3.21", "app:keep", "app:v1"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_name_given_to_a_dangling_image_takes_it_back() {
        let root = std::env::temp_dir().join(format!("ctrs-store-retag-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let (old, new) = (image_of(&store, "app:v1", "old"), image_of(&store, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(new.clone()).unwrap();
        let dangling = store.find(&old.config_digest).unwrap().unwrap();
        store.put_image(dangling.tagged("app:back".into())).unwrap();
        assert_eq!(names(&store), ["app:back", "app:v1"]);

        // The build mirror's records are not names: one with the config of
        // a dangling image leaves it.
        store.put_image(image_of(&store, "app:v1", "newer")).unwrap();
        store.put_record(Image { name: "b1:latest".into(), ..new.clone() }).unwrap();
        assert_eq!(names(&store), ["app:back", "app:v1", "b1:latest", new.config_digest.as_str()]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_forgets_the_image_its_tag_held_and_rmi_force_keeps_it() {
        let root = std::env::temp_dir().join(format!("ctrs-store-forget-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let (old, new) = (image_of(&store, "app:v1", "old"), image_of(&store, "app:v1", "new"));
        store.put_image(old).unwrap();
        store.name_image(new.clone(), Previous::Forgotten).unwrap();
        assert_eq!(names(&store), ["app:v1"]);

        store.put_image(new.tagged("app:v2".into())).unwrap();
        assert_eq!(store.untag_image("app:v2").unwrap().map(|i| i.name).as_deref(), Some("app:v2"));
        assert_eq!(names(&store), ["app:v1"], "another name still holds it");
        store.untag_image("app:v1").unwrap();
        assert_eq!(names(&store), [new.config_digest.as_str()], "the last name leaves it dangling");
        assert!(store.blobs_of(&new).iter().all(|d| store.blob_path(d).unwrap().is_file()));
        assert_eq!(store.untag_image("app:v1").unwrap(), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_put_image_keeps_every_image() {
        let root = std::env::temp_dir().join(format!("ctrs-store-race-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        fn image(name: String) -> Image {
            Image {
                name,
                digest: format!("sha256:{}", "d".repeat(64)),
                index_digest: None,
                config_digest: format!("sha256:{}", "c".repeat(64)),
                layers: Vec::new(),
                size: 0,
                platform: "linux/arm64".into(),
                created: String::new(),
                pulled_at: 0,
                config: RunConfig::default(),
                root: None,
            }
        }
        let store = &store;
        std::thread::scope(|s| {
            for i in 0..8 {
                s.spawn(move || {
                    for n in 0..8 {
                        store.put_image(image(format!("img-{i}-{n}:latest"))).unwrap();
                    }
                });
            }
        });
        assert_eq!(store.images().unwrap().len(), 64);
        fs::remove_dir_all(&root).unwrap();
    }
}
