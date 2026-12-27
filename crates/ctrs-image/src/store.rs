//! Content-addressed blob store and the image index on the host.
//!
//! Layout under the data directory:
//!
//! ```text
//! blobs/sha256/<hex>     compressed layers, configs, and the manifests and indexes of
//!                        image roots, exactly as the registry or BuildKit served them
//! images.json            the image index
//! sources.json           the repositories each manifest here came from or went to
//! annotations.json       the annotations of the descriptor each root was stored under
//! referrers.json         the registry referrers kept with each manifest
//! tmp/                   in-flight downloads, renamed into blobs/ once verified
//! ```
//!
//! A blob stays while an image record reaches it or a [`Lease`] holds it;
//! [`Store::collect`] frees the rest. The layers unpacked from the blobs live
//! elsewhere and go by the same rule: [`Store::with_kept`], after each
//! [`Store::on_freed`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

/// The most an image config may be: real ones are a few KB.
pub const MAX_CONFIG: u64 = 16 << 20;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::reference::Reference;
use crate::registry::Platform;

/// How BuildKit marks an index entry that attests another: its
/// `REFERENCE_TYPE` annotation is this, and `REFERENCE_DIGEST` names the
/// manifest it attests.
pub(crate) const ATTESTATION: &str = "attestation-manifest";
pub(crate) const REFERENCE_TYPE: &str = "vnd.docker.reference.type";
pub(crate) const REFERENCE_DIGEST: &str = "vnd.docker.reference.digest";
pub(crate) const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub(crate) const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub(crate) const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
/// The config media types of an image, as containerd tells an image's
/// manifest from another artifact's.
const IMAGE_CONFIGS: [&str; 2] = [OCI_CONFIG, "application/vnd.docker.container.image.v1+json"];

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

    /// What makes records one image under several names, as an image's
    /// target does in Docker's containerd store: its root, or for a record
    /// without one its config digest, ctrs's image id.
    pub fn identity(&self) -> &str {
        self.root.as_deref().unwrap_or(&self.config_digest)
    }

    /// The name as containerd keeps and orders it (`docker.io/library/alpine:3.22`);
    /// a dangling record's id, or a name that does not parse, as it is.
    pub fn full_name(&self) -> String {
        if self.is_dangling() {
            return self.name.clone();
        }
        Reference::parse(&self.name).map(|r| r.full()).unwrap_or_else(|_| self.name.clone())
    }

    /// This name's entry in RepoDigests, as Docker's containerd store names
    /// each name's repository with the image's target: the digest the record
    /// holds for its repository, else its root. None for a dangling image,
    /// and for one with neither, such as a commit, whose manifest ctrs does
    /// not keep.
    pub fn name_digest(&self) -> Option<String> {
        if self.is_dangling() {
            return None;
        }
        self.repo_digest().or_else(|| self.root.as_ref().map(|root| format!("{}@{root}", self.repo())))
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

/// One manifest of an image, as Docker's containerd store summarizes it
/// for `docker images`.
#[derive(Debug, Clone, PartialEq)]
pub struct ManifestSummary {
    pub digest: String,
    /// Its descriptor as its index lists it, or the root's own.
    pub descriptor: Value,
    /// The manifest, its config and every layer are here.
    pub available: bool,
    /// The bytes of it that are here: the manifest, its config, its layers.
    pub content: u64,
    pub kind: ManifestKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ManifestKind {
    /// An image for `platform`; `config` and `layers` are empty when its
    /// manifest is not here.
    Image { platform: Value, config: String, layers: Vec<String> },
    /// An attestation of the image manifest `of`.
    Attestation { of: String },
    /// Anything else, such as a manifest whose config is not an image's.
    Unknown,
}

#[derive(Debug)]
pub struct Store {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    root: PathBuf,
    leases: Mutex<Leases>,
    on_freed: OnceLock<OnFreed>,
}

struct OnFreed(Box<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for OnFreed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnFreed")
    }
}

/// What each live [`Lease`] holds, by lease.
#[derive(Debug, Default)]
struct Leases {
    next: u64,
    held: HashMap<u64, Held>,
    /// How often something was freed around the leases: blobs
    /// ([`Store::collect`]) or unpacked layers ([`Store::with_kept`]).
    sweeps: u64,
}

#[derive(Debug)]
struct Held {
    digests: BTreeSet<String>,
    /// `sweeps` when the lease began: a later one may have spared something
    /// for this lease alone.
    since: u64,
    /// Whether the lease wrote a blob, which no record may name.
    wrote: bool,
}

impl Leases {
    /// Every digest a live lease holds, for a sweep that spares them.
    fn spared(&mut self) -> BTreeSet<String> {
        self.sweeps += 1;
        self.held.values().flat_map(|h| h.digests.iter().cloned()).collect()
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Serializes the image index's read-modify-write across the engine's
/// threads: two pulls finishing together, or a pull and a tag, would
/// otherwise each read the same base list and the last rename would drop
/// the other's image. The blobs are safe regardless (digest-verified,
/// atomic rename); the index is the shared mutable part. The cross-engine
/// case is the data root's flock (see the daemon).
static INDEX_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);

/// Each manifest's sources: digest → registry host → repositories.
type Sources = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

/// Each root's descriptor annotations: digest → key → value.
type Annotations = BTreeMap<String, BTreeMap<String, String>>;

/// Each manifest's kept registry referrers: subject digest → manifests.
type Referrers = BTreeMap<String, BTreeSet<String>>;

/// The builds that produced each manifest root: digest → build ref →
/// the time it ran (RFC 3339 with nanoseconds).
type Builds = BTreeMap<String, BTreeMap<String, String>>;

const SOURCES: &str = "sources.json";
const ANNOTATIONS: &str = "annotations.json";
const REFERRERS: &str = "referrers.json";
const BUILDS: &str = "buildrefs.json";

/// A registry's host as containerd keys its source labels, the host of
/// `dummy://REGISTRY`: without the port, and an IPv6 address without its
/// brackets.
fn source_host(registry: &str) -> String {
    match registry.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(bracketed).to_owned(),
        None => registry.split(':').next().unwrap_or(registry).to_owned(),
    }
}

/// The filesystem-safe hexadecimal part of a SHA-256 digest.
pub fn digest_hex(digest: &str) -> io::Result<&str> {
    let h = digest.strip_prefix("sha256:").unwrap_or_default();
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid sha256 digest {digest:?}")));
    }
    Ok(h)
}

/// What [`keep_room`] holds back at least: room for the records of some
/// dozens of containers, or of some hundreds of images.
pub const ROOM: u64 = 256 << 10;

/// Has the file `room` take up `size` bytes of the disk, so that it can be
/// deleted for records that must be written when the disk is full.
pub fn keep_room(room: &Path, size: u64) -> io::Result<()> {
    let has = fs::metadata(room).map_or(0, |m| m.len());
    if has >= size {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new().append(true).create(true).open(room)?;
    // Not zeros, which some filesystems don't store.
    let part = [0x55; 16 << 10];
    let mut left = size - has;
    while left > 0 {
        let n = left.min(part.len() as u64);
        file.write_all(&part[..n as usize])?;
        left -= n;
    }
    Ok(())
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
        Ok(Store { inner: Arc::new(Inner { root, leases: Mutex::default(), on_freed: OnceLock::new() }) })
    }

    /// Removes what a killed daemon's pulls and loads left half-written in
    /// `tmp`, and returns the bytes that frees: nothing reads such a file again,
    /// and each may be as large as a layer. Only for the process that owns the
    /// store, before it writes to it.
    pub fn clear_unfinished(&self) -> io::Result<u64> {
        let mut freed = 0;
        for entry in fs::read_dir(self.root().join("tmp"))? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_file() {
                fs::remove_file(entry.path())?;
                freed += meta.len();
            }
        }
        // A store from before it was kept has none.
        let _ = keep_room(&self.room(), ROOM);
        Ok(freed)
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// The file that [`keep_room`] fills for the image index.
    fn room(&self) -> PathBuf {
        self.root().join("images.reserve")
    }

    fn leases(&self) -> MutexGuard<'_, Leases> {
        self.inner.leases.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A lease for one operation that writes blobs, or relies on ones it
    /// found, before an image record names them.
    pub fn lease(&self) -> Lease {
        let mut leases = self.leases();
        let id = leases.next;
        leases.next += 1;
        let since = leases.sweeps;
        leases.held.insert(id, Held { digests: BTreeSet::new(), since, wrote: false });
        Lease { store: Store { inner: self.inner.clone() }, id }
    }

    /// Calls `f` each time blobs were freed, from the thread that freed them
    /// and with no lock of the store held: whatever was made from those blobs
    /// may be unused now. Set once.
    pub fn on_freed(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.inner.on_freed.set(OnFreed(Box::new(f)));
    }

    fn freed(&self) {
        if let Some(OnFreed(f)) = self.inner.on_freed.get() {
            f();
        }
    }

    /// Gives `f` every digest an image record reaches or a live lease holds,
    /// to free what was made from any other blob. No lease can hold anything
    /// new until `f` returns, so whoever holds a digest and then finds what
    /// was made from it keeps it. An image record or a manifest here that
    /// cannot be read is an error, and `f` does not run. `f` must not take
    /// or drop a lease.
    pub fn with_kept<R>(&self, f: impl FnOnce(BTreeSet<String>) -> R) -> io::Result<R> {
        let one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut leases = self.leases();
        let mut keep = leases.spared();
        let referrers: Referrers = self.read_doc(REFERRERS)?;
        for image in self.images()? {
            keep.extend(self.reachable(&image, &referrers)?);
        }
        // A new record names blobs a lease holds or another record reaches,
        // so the records may change while `f` runs.
        drop(one_writer);
        Ok(f(keep))
    }

    /// Frees every blob no image record reaches and no live lease holds,
    /// and returns how many bytes that was. Records cannot change and
    /// leases cannot hold anything new meanwhile. A manifest a record
    /// reaches that is here but unreadable stops it before it frees
    /// anything; files whose names are not blob digests stay.
    pub fn collect(&self) -> io::Result<u64> {
        let (bytes, any) = self.collect_locked()?;
        if any {
            self.freed();
        }
        Ok(bytes)
    }

    /// The bytes [`Store::collect`] freed, and whether any blob went.
    fn collect_locked(&self) -> io::Result<(u64, bool)> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut leases = self.leases();
        let mut keep = leases.spared();
        let mut referrers: Referrers = self.read_doc(REFERRERS)?;
        for image in self.images()? {
            keep.extend(self.reachable(&image, &referrers)?);
        }
        let mut freed = 0;
        let mut freed_any = false;
        for entry in fs::read_dir(self.root().join("blobs/sha256"))? {
            let entry = entry?;
            let Some(digest) = entry.file_name().to_str().map(|hex| format!("sha256:{hex}")) else { continue };
            if digest_hex(&digest).is_err() || keep.contains(&digest) {
                continue;
            }
            let size = entry.metadata()?.len();
            match fs::remove_file(entry.path()) {
                Ok(()) => freed += size,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            freed_any = true;
        }
        if freed_any {
            let here = |digest: &String| self.blob_path(digest).is_ok_and(|p| p.is_file());
            let mut sources: Sources = self.read_doc(SOURCES)?;
            let labelled = sources.len();
            sources.retain(|digest, _| here(digest));
            if sources.len() != labelled {
                self.write_doc(SOURCES, &sources)?;
            }
            let mut annotations: Annotations = self.read_doc(ANNOTATIONS)?;
            let annotated = annotations.len();
            annotations.retain(|digest, _| here(digest));
            if annotations.len() != annotated {
                self.write_doc(ANNOTATIONS, &annotations)?;
            }
            let mut builds: Builds = self.read_doc(BUILDS)?;
            let built = builds.len();
            builds.retain(|digest, _| here(digest));
            if builds.len() != built {
                self.write_doc(BUILDS, &builds)?;
            }
            let before = referrers.clone();
            referrers.retain(|subject, of| {
                of.retain(|r| here(r));
                here(subject) && !of.is_empty()
            });
            if referrers != before {
                self.write_doc(REFERRERS, &referrers)?;
            }
        }
        Ok((freed, freed_any))
    }

    /// Keeps `referrers`, manifests here, as referrers of `subject`, as
    /// containerd labels the attestation a pull fetched with the signatures
    /// the registry lists for it, and what a load's index.json lists with
    /// a subject: they stay while `subject` does, and a save lists them.
    pub fn add_referrers(&self, subject: &str, referrers: BTreeSet<String>) -> io::Result<()> {
        if referrers.is_empty() {
            return Ok(());
        }
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Referrers = self.read_doc(REFERRERS)?;
        let kept = all.entry(subject.to_owned()).or_default();
        let before = kept.len();
        kept.extend(referrers);
        if kept.len() != before { self.write_doc(REFERRERS, &all) } else { Ok(()) }
    }

    /// Each kept referrer here of a manifest `root` reaches, or of such a
    /// referrer, as (subject, referrer).
    pub fn root_referrers(&self, root: &str) -> io::Result<Vec<(String, String)>> {
        let referrers: Referrers = self.read_doc(REFERRERS)?;
        let mut todo: Vec<String> = self.root_manifests(root).into_iter().map(|(d, _)| d).collect();
        let mut seen: BTreeSet<String> = todo.iter().cloned().collect();
        let mut out = Vec::new();
        while let Some(subject) = todo.pop() {
            for r in referrers.get(&subject).into_iter().flatten().filter(|r| self.blob_path(r).is_ok_and(|p| p.is_file())) {
                out.push((subject.clone(), r.clone()));
                if seen.insert(r.clone()) {
                    todo.push(r.clone());
                }
            }
        }
        Ok(out)
    }

    /// Labels `root`, and every manifest it reaches that is here, with the
    /// repository `r` names, as containerd labels what a pull fetches and
    /// what a push sends (`containerd.io/distribution.source.HOST`), by the
    /// registry's host without its port. A repository is listed once.
    pub fn add_source(&self, root: &str, r: &Reference) -> io::Result<()> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let manifests = self.root_manifests(root);
        if manifests.is_empty() {
            return Ok(());
        }
        let host = source_host(&r.registry);
        let mut sources: Sources = self.read_doc(SOURCES)?;
        for (digest, _) in manifests {
            sources.entry(digest).or_default().entry(host.clone()).or_default().insert(r.repository.clone());
        }
        self.write_doc(SOURCES, &sources)
    }

    /// `digest`'s source labels as containerd keeps them: each host's key,
    /// and its repositories in order, joined by commas.
    pub fn source_labels(&self, digest: &str) -> io::Result<BTreeMap<String, String>> {
        let mut sources: Sources = self.read_doc(SOURCES)?;
        Ok(sources
            .remove(digest)
            .unwrap_or_default()
            .into_iter()
            .map(|(host, repos)| (format!("containerd.io/distribution.source.{host}"), repos.into_iter().collect::<Vec<_>>().join(",")))
            .collect())
    }

    /// Keeps `annotations` as those of the descriptor `root` was stored
    /// under, as containerd keeps an image's target: a build's names the
    /// config of a manifest root, a load keeps what its index.json said, a
    /// pull's has none. Replaces what `root` had.
    pub fn annotate_root(&self, root: &str, annotations: BTreeMap<String, String>) -> io::Result<()> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Annotations = self.read_doc(ANNOTATIONS)?;
        let changed = if annotations.is_empty() { all.remove(root).is_some() } else { all.insert(root.to_owned(), annotations.clone()) != Some(annotations) };
        if changed { self.write_doc(ANNOTATIONS, &all) } else { Ok(()) }
    }

    /// The annotations of the descriptor `root` was stored under.
    pub fn root_annotations(&self, root: &str) -> io::Result<BTreeMap<String, String>> {
        Ok(self.read_doc::<Annotations>(ANNOTATIONS)?.remove(root).unwrap_or_default())
    }

    /// Keeps that the build `build_ref` made `root`, run at `created`
    /// (RFC 3339), as dockerd's exporter labels its content
    /// (`moby/build.ref.REF` = `{"createdAt": ...}`) and as image
    /// inspect's `Identity.Build` reports it.
    pub fn add_build(&self, root: &str, build_ref: &str, created: &str) -> io::Result<()> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Builds = self.read_doc(BUILDS)?;
        let refs = all.entry(root.to_owned()).or_default();
        if refs.get(build_ref) == Some(&created.to_owned()) {
            return Ok(());
        }
        refs.insert(build_ref.to_owned(), created.to_owned());
        self.write_doc(BUILDS, &all)
    }

    /// The builds that made `root`, each with the time it ran.
    pub fn builds(&self, root: &str) -> io::Result<BTreeMap<String, String>> {
        Ok(self.read_doc::<Builds>(BUILDS)?.remove(root).unwrap_or_default())
    }

    /// One of the store's JSON documents beside the image index; absent
    /// is empty.
    fn read_doc<T: serde::de::DeserializeOwned + Default>(&self, name: &str) -> io::Result<T> {
        match fs::read(self.root().join(name)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {e}"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e),
        }
    }

    fn write_doc<T: serde::Serialize>(&self, name: &str, doc: &T) -> io::Result<()> {
        let tmp = self.root().join("tmp").join(name);
        self.put_in_place(&tmp, name, &serde_json::to_vec(doc).map_err(io::Error::other)?)
    }

    /// Writes `bytes` to `tmp`, on the disk before it becomes the store's
    /// file `name`. One that can't be written leaves nothing in the way.
    fn put_in_place(&self, tmp: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
        let write = || {
            let mut f = fs::File::create(tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            fs::rename(tmp, self.root().join(name))
        };
        write().inspect_err(|_| {
            let _ = fs::remove_file(tmp);
        })?;
        fs::File::open(self.root())?.sync_all()
    }

    /// The blobs `image` keeps, as [`Store::blobs_of`] finds them, but an
    /// error for a manifest that is here and cannot be read, where
    /// `blobs_of` ends that branch.
    fn reachable(&self, image: &Image, referrers: &Referrers) -> io::Result<BTreeSet<String>> {
        let mut out = BTreeSet::from([image.config_digest.clone()]);
        out.extend(image.layers.iter().map(|l| l.digest.clone()));
        let mut todo: Vec<String> = image.root.iter().cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(digest) = todo.pop() {
            out.insert(digest.clone());
            if digest_hex(&digest).is_err() || !seen.insert(digest.clone()) {
                continue;
            }
            let m = match self.read_manifest(&digest) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            todo.extend(m["manifests"].as_array().into_iter().flatten().filter_map(|c| c["digest"].as_str()).map(str::to_owned));
            todo.extend(referrers.get(&digest).into_iter().flatten().cloned());
            out.extend(std::iter::once(&m["config"]).chain(m["layers"].as_array().into_iter().flatten()).filter_map(|b| b["digest"].as_str()).map(str::to_owned));
        }
        Ok(out)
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
    /// (attestations and nested indexes too), each manifest's config and
    /// layers, and each kept referrer with its config and layers. A
    /// manifest the store does not have ends its branch.
    pub(crate) fn root_blobs(&self, root: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::from([root.to_owned()]);
        let referrers = self.root_referrers(root).unwrap_or_default().into_iter().map(|(_, r)| r);
        let manifests = self.root_manifests(root).into_iter().chain(referrers.filter_map(|r| Some((r.clone(), self.read_manifest(&r).ok()?))));
        for (digest, m) in manifests {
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
    /// a manifest, or the manifest here that an index lists for this
    /// machine's platform; its first platform if it lists none for it. Err
    /// if that manifest's config or layers are not in the store.
    pub(crate) fn root_image(&self, name: String, root: &str) -> io::Result<Image> {
        let m = self.read_manifest(root)?;
        if m["manifests"].is_null() {
            return self.manifest_image(name, root, root)?.ok_or_else(|| missing_content(root));
        }
        let mut entries = platform_entries(&m, &Platform::host_linux());
        if entries.is_empty() {
            entries.extend(image_entries(&m).next());
        }
        let wanted = entries.first().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("index {root} lists no image")))?;
        let manifest = wanted["digest"].as_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("index {root}: an entry without a digest")))?;
        self.first_here(&name, root, &entries)?.ok_or_else(|| missing_content(manifest))
    }

    /// `image` for another platform its root lists: the record for that
    /// platform's manifest whose config and layers are in the store.
    pub fn platform_image(&self, image: &Image, platform: &Platform) -> io::Result<Option<Image>> {
        let Some(root) = image.root.as_deref() else { return Ok(None) };
        let index = self.read_manifest(root)?;
        self.first_here(&image.name, root, &platform_entries(&index, platform))
    }

    /// The record for the first of `entries` that is in the store: what an
    /// older engine pulled, or an archive holds, may be another variant than
    /// a pull takes now.
    fn first_here(&self, name: &str, root: &str, entries: &[&Value]) -> io::Result<Option<Image>> {
        for manifest in entries.iter().filter_map(|e| e["digest"].as_str()) {
            if let Some(image) = self.manifest_image(name.to_owned(), root, manifest)? {
                return Ok(Some(image));
            }
        }
        Ok(None)
    }

    /// The image whose config is `config_digest`: a record, or the record
    /// for a manifest in a record's root, which `--platform` makes
    /// containers from. Not one whose removal is under way.
    pub fn config_image(&self, config_digest: &str) -> io::Result<Option<Image>> {
        let images = {
            let _no_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            self.images()?
        };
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
    ///
    /// # Errors
    ///
    /// Reading the manifest or its config from the store fails, or one of
    /// them is not what it should be.
    pub fn manifest_image(&self, name: String, root: &str, manifest: &str) -> io::Result<Option<Image>> {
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

    /// Every manifest `image`'s root reaches, in the order its indexes list
    /// them, as Docker's containerd store walks an image's target. An image
    /// without a root, or whose root is not here, has the manifest a push of
    /// it would send.
    pub fn manifest_summaries(&self, image: &Image) -> Vec<ManifestSummary> {
        let root = image.root.as_deref().and_then(|r| Some((r, self.read_manifest(r).ok()?)));
        let Some((root, m)) = root else { return self.record_summary(image).into_iter().collect() };
        let mut out = Vec::new();
        if m["manifests"].is_array() {
            self.index_summaries(&m, &mut BTreeSet::from([root.to_owned()]), &mut out);
        } else {
            out.push(self.manifest_summary(json!({"mediaType": media_type(&m, None), "digest": root, "size": self.blob_len(root).unwrap_or(0)}), root));
        }
        out
    }

    /// The descriptor of `image`'s root, as containerd's image target is:
    /// its index or manifest; for an image recorded without one, the
    /// manifest a push of it sends. None if neither is here.
    pub fn root_descriptor(&self, image: &Image) -> Option<Value> {
        let Some(root) = image.root.as_deref() else { return self.record_summary(image).map(|s| s.descriptor) };
        let m = self.read_manifest(root).ok()?;
        Some(json!({"mediaType": media_type(&m, None), "digest": root, "size": self.blob_len(root)?}))
    }

    fn index_summaries(&self, index: &Value, seen: &mut BTreeSet<String>, out: &mut Vec<ManifestSummary>) {
        for entry in index["manifests"].as_array().into_iter().flatten() {
            let Some(digest) = entry["digest"].as_str() else { continue };
            if !seen.insert(digest.to_owned()) {
                continue;
            }
            let listed = entry["mediaType"].as_str().unwrap_or_default();
            match self.read_manifest(digest) {
                Ok(m) if m["manifests"].is_array() => self.index_summaries(&m, seen, out),
                _ if listed == OCI_INDEX || listed == DOCKER_LIST => {}
                _ => out.push(self.manifest_summary(entry.clone(), digest)),
            }
        }
    }

    fn manifest_summary(&self, descriptor: Value, digest: &str) -> ManifestSummary {
        let m = self.read_manifest(digest).ok();
        let here = |d: &str| self.blob_path(d).is_ok_and(|p| p.is_file());
        let (mut content, mut available) = (0, false);
        let (mut config, mut layers) = (String::new(), Vec::new());
        if let Some(m) = &m {
            content += self.blob_len(digest).unwrap_or(0);
            let blobs: Vec<&Value> = std::iter::once(&m["config"]).chain(m["layers"].as_array().into_iter().flatten()).collect();
            available = blobs.iter().all(|b| b["digest"].as_str().is_some_and(here));
            content += blobs.iter().filter(|b| b["digest"].as_str().is_some_and(here)).filter_map(|b| b["size"].as_u64()).sum::<u64>();
            config = m["config"]["digest"].as_str().unwrap_or_default().to_owned();
            layers = m["layers"].as_array().into_iter().flatten().filter_map(|l| l["digest"].as_str()).map(str::to_owned).collect();
        }
        let annotations = &descriptor["annotations"];
        let kind = if annotations[REFERENCE_TYPE].as_str() == Some(ATTESTATION) {
            match annotations[REFERENCE_DIGEST].as_str() {
                Some(of) => ManifestKind::Attestation { of: of.to_owned() },
                None => ManifestKind::Unknown,
            }
        } else if m.as_ref().is_some_and(|m| m["config"]["mediaType"].as_str().is_some_and(|t| !IMAGE_CONFIGS.contains(&t))) {
            ManifestKind::Unknown
        } else {
            let platform = if descriptor["platform"].is_object() { descriptor["platform"].clone() } else { self.config_platform(&config) };
            ManifestKind::Image { platform, config, layers }
        };
        ManifestSummary { digest: digest.to_owned(), descriptor, available, content, kind }
    }

    /// The summary of the manifest a push of a rootless `image` sends, made
    /// from its record and counted as if it were here; None if its config
    /// is not here.
    fn record_summary(&self, image: &Image) -> Option<ManifestSummary> {
        let bytes = crate::registry::record_manifest(self, image).ok()?;
        let digest = sha256_digest(&bytes);
        let present: Vec<&Layer> = image.layers.iter().filter(|l| self.blob_path(&l.digest).is_ok_and(|p| p.is_file())).collect();
        let config_size = self.blob_len(&image.config_digest)?;
        Some(ManifestSummary {
            descriptor: json!({"mediaType": OCI_MANIFEST, "digest": digest, "size": bytes.len()}),
            digest,
            available: present.len() == image.layers.len(),
            content: bytes.len() as u64 + config_size + present.iter().map(|l| l.size).sum::<u64>(),
            kind: ManifestKind::Image {
                platform: self.config_platform(&image.config_digest),
                config: image.config_digest.clone(),
                layers: image.layers.iter().map(|l| l.digest.clone()).collect(),
            },
        })
    }

    /// The OCI platform an image config names, as Docker reads it from a
    /// config for a manifest its index lists without one.
    fn config_platform(&self, config: &str) -> Value {
        let cfg: Value = self.read_config(config).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        config_platform_of(&cfg)
    }

    /// The platform an index entry names: the one it lists, else the one its
    /// manifest's config names, as Docker reads a config for a manifest its
    /// index lists without one. Null when neither is here.
    pub(crate) fn listed_platform(&self, entry: &Value) -> Value {
        if entry["platform"].is_object() {
            return entry["platform"].clone();
        }
        let manifest = entry["digest"].as_str().and_then(|d| self.read_manifest(d).ok());
        match manifest.as_ref().and_then(|m| m["config"]["digest"].as_str()) {
            Some(config) => self.config_platform(config),
            None => Value::Null,
        }
    }

    /// Frees one platform's content of `image`, as Docker's containerd store
    /// deletes a platform: the manifest `manifest` names, with its config and
    /// layers, unless another image record reaches them. A record whose
    /// platform has no manifest here (a commit, an import) is freed from its
    /// own config and layers. Answers whether anything went.
    pub fn free_platform(&self, image: &Image, manifest: &str) -> io::Result<bool> {
        let freed = {
            let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let content = self.platform_content(image, manifest);
            let mut leases = self.leases();
            let mut keep = leases.spared();
            let referrers: Referrers = self.read_doc(REFERRERS)?;
            for other in self.images()?.iter().filter(|i| i.identity() != image.identity()) {
                keep.extend(self.reachable(other, &referrers)?);
            }
            let mut freed = false;
            for digest in &content {
                if keep.contains(digest) {
                    continue;
                }
                match fs::remove_file(self.blob_path(digest)?) {
                    Ok(()) => freed = true,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            freed
        };
        if freed {
            let _ = self.collect();
            self.freed();
        }
        Ok(freed)
    }

    /// The blobs one platform of `image` is: the manifest `manifest` names
    /// with its config and layers, or the record's own config and layers for
    /// a record with no manifest here.
    fn platform_content(&self, image: &Image, manifest: &str) -> BTreeSet<String> {
        let here = self.read_manifest(manifest).ok().filter(|m| m["config"]["digest"].is_string());
        match here {
            Some(m) => std::iter::once(manifest.to_owned()).chain(std::iter::once(&m["config"]).chain(m["layers"].as_array().into_iter().flatten()).filter_map(|b| b["digest"].as_str()).map(str::to_owned)).collect(),
            None => std::iter::once(image.config_digest.clone()).chain(image.layers.iter().map(|l| l.digest.clone())).collect(),
        }
    }

    /// `image`'s size as Docker's image inspect counts it: its root when
    /// that is an index, then its own manifest, its config and its layers,
    /// whether or not they are here. Without a root, the manifest a push
    /// would send stands for its own.
    pub fn inspect_size(&self, image: &Image) -> u64 {
        let layers: u64 = image.layers.iter().map(|l| l.size).sum();
        let config = self.blob_len(&image.config_digest).unwrap_or(0);
        let manifests = match image.root.as_deref().filter(|r| self.blob_path(r).is_ok_and(|p| p.is_file())) {
            Some(root) => match self.root_identity(root, &image.config_digest) {
                (manifest, Some(index)) => self.blob_len(&index).unwrap_or(0) + self.blob_len(&manifest).unwrap_or(0),
                (manifest, None) => self.blob_len(&manifest).unwrap_or(0),
            },
            None => crate::registry::record_manifest(self, image).map_or(0, |b| b.len() as u64),
        };
        manifests + config + layers
    }

    fn blob_len(&self, digest: &str) -> Option<u64> {
        Some(fs::metadata(self.blob_path(digest).ok()?).ok()?.len())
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
        Ok(self.root().join("blobs/sha256").join(digest_hex(digest)?))
    }

    /// True if the blob is present with the expected size. Blobs are only
    /// renamed into place after their digest was verified, so presence is proof.
    pub fn has_blob(&self, digest: &str, size: u64) -> bool {
        self.blob_path(digest).is_ok_and(|p| fs::metadata(p).is_ok_and(|m| m.len() == size))
    }

    pub fn images(&self) -> io::Result<Vec<Image>> {
        match fs::read(self.root().join("images.json")) {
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
        let dropped = {
            let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut images = self.images()?;
            let before = images.len();
            let held = images.iter().position(|i| i.name == image.name).map(|p| images.remove(p));
            if !image.is_dangling() {
                images.retain(|i| !(i.is_dangling() && i.same_image(&image)));
            }
            if let Some(old) = held.filter(|old| previous == Previous::Dangles && !old.is_dangling() && !old.same_image(&image)) {
                keep_unnamed(&mut images, &old);
            }
            images.push(image);
            self.write_index(&images, false)?;
            images.len() <= before
        };
        if dropped {
            let _ = self.collect();
        }
        Ok(())
    }

    /// Removes the name `name` and keeps its image dangling if no other name
    /// holds it, as `docker rmi --force` does to an image a container uses.
    /// Frees no blob.
    pub fn untag_image(&self, name: &str) -> io::Result<Option<Image>> {
        self.untag_where(|i| i.name == name)
    }

    /// [`Store::untag_image`] for `image`'s name while it is still its, as
    /// [`Store::remove_same`].
    pub fn untag_same(&self, image: &Image) -> io::Result<Option<Image>> {
        self.untag_where(|i| i.name == image.name && i.same_image(image))
    }

    fn untag_where(&self, which: impl Fn(&Image) -> bool) -> io::Result<Option<Image>> {
        let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut images = self.images()?;
        let Some(pos) = images.iter().position(which) else { return Ok(None) };
        let removed = images.remove(pos);
        if !removed.is_dangling() {
            keep_unnamed(&mut images, &removed);
        }
        self.write_index(&images, true)?;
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
        self.write_index(&images, false)
    }

    /// Removes the image and frees the blobs nothing else keeps, also when
    /// the disk is full: that is how to make room.
    pub fn remove_image(&self, name: &str) -> io::Result<Option<Image>> {
        self.remove_where(|i| i.name == name, || false)
    }

    /// [`Store::remove_image`] for one that was looked at first. None when
    /// its name is gone or is another image's by now: a pull or a tag may
    /// give it to one that nobody looked at, and that may be in use. Nor
    /// does its last name go if it is `in_use` by now.
    pub fn remove_same(&self, image: &Image, in_use: impl Fn() -> bool) -> io::Result<Option<Image>> {
        self.remove_where(|i| i.name == image.name && i.same_image(image), in_use)
    }

    /// Whether the store has `image`, under any name.
    pub fn has(&self, image: &Image) -> io::Result<bool> {
        Ok(self.images()?.iter().any(|i| i.same_image(image)))
    }

    fn remove_where(&self, which: impl Fn(&Image) -> bool, in_use: impl Fn() -> bool) -> io::Result<Option<Image>> {
        let removed = {
            let _one_writer = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut images = self.images()?;
            let Some(pos) = images.iter().position(which) else { return Ok(None) };
            let removed = images.remove(pos);
            if !images.iter().any(|i| i.same_image(&removed)) && in_use() {
                return Ok(None);
            }
            self.write_index(&images, true)?;
            removed
        };
        let _ = self.collect();
        let _ = keep_room(&self.room(), ROOM);
        Ok(Some(removed))
    }

    /// Writes the image index. `must` is for one that names less, which may
    /// use the room kept for it on a full disk.
    fn write_index(&self, images: &[Image], must: bool) -> io::Result<()> {
        let tmp = self.root().join("tmp/images.json");
        let bytes = serde_json::to_vec_pretty(images).map_err(io::Error::other)?;
        let write = || self.put_in_place(&tmp, "images.json", &bytes);
        let mut written = write();
        if must && written.as_ref().is_err_and(|e| matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)) && fs::remove_file(self.room()).is_ok() {
            written = write();
        }
        written?;
        // The file this one replaced has made room again.
        let _ = keep_room(&self.room(), ROOM.max(2 * bytes.len() as u64));
        Ok(())
    }
}

/// The blobs one operation in flight relies on: ones it writes, and ones
/// it found present and will name in a record. The collector keeps every
/// blob a live lease holds. A digest is held before it is looked for or
/// written, so nothing found present can be freed before the record that
/// names it is written. Dropping the lease lets its blobs go, and collects
/// if that can free anything. The unpacked layers of those blobs are held
/// with them ([`Store::with_kept`]). Leases live in memory only, so none
/// outlives the engine that took it.
#[derive(Debug)]
pub struct Lease {
    store: Store,
    id: u64,
}

impl Lease {
    /// Holds `digest`, whether or not the store has it yet: what a
    /// caller has been shown stays until the lease ends.
    pub fn hold(&self, digest: &str) {
        if let Some(held) = self.store.leases().held.get_mut(&self.id) {
            held.digests.insert(digest.to_owned());
        }
    }

    /// The image `find` gives, with every blob of it held, to record it
    /// again. It is looked up once more when they are: one removed before
    /// that may have lost them.
    pub fn hold_image<E>(&self, mut find: impl FnMut() -> Result<Image, E>) -> Result<Image, E> {
        let mut image = find()?;
        loop {
            for digest in self.store.blobs_of(&image) {
                self.hold(&digest);
            }
            let now = find()?;
            if now.same_image(&image) {
                return Ok(now);
            }
            image = now;
        }
    }

    /// Notes that this lease writes a blob, so its end collects.
    fn writes(&self) {
        if let Some(held) = self.store.leases().held.get_mut(&self.id) {
            held.wrote = true;
        }
    }

    /// Holds `digest`, then says whether the store has it with `size` bytes.
    pub fn has_blob(&self, digest: &str, size: u64) -> bool {
        self.hold(digest);
        self.store.has_blob(digest, size)
    }

    /// Holds `digest`, then says whether the store has it at any size.
    pub fn has(&self, digest: &str) -> bool {
        self.hold(digest);
        self.store.blob_path(digest).is_ok_and(|p| p.is_file())
    }

    /// Holds `digest` and starts writing it.
    pub fn blob_writer(&self, digest: &str) -> io::Result<BlobWriter> {
        let root = self.store.root();
        let tmp = root.join("tmp").join(format!("{}.{}.{}", digest_hex(digest)?, std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        self.hold(digest);
        self.writes();
        Ok(BlobWriter { file: File::create(&tmp)?, hasher: Sha256::new(), tmp, dest: self.store.blob_path(digest)?, expected: digest.to_owned(), written: 0 })
    }

    /// A writer for a blob whose digest is not known yet (`docker load`):
    /// it is named after what was written, and held, once `finish` is called.
    pub fn ingest(&self) -> io::Result<Ingest<'_>> {
        self.writes();
        let tmp = self.store.root().join("tmp").join(format!("ingest.{}.{}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        Ok(Ingest { file: File::create(&tmp)?, hasher: Sha256::new(), tmp, lease: self, written: 0 })
    }

    pub fn store(&self) -> &Store {
        &self.store
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let (wrote, spared) = {
            let mut leases = self.store.leases();
            let sweeps = leases.sweeps;
            leases.held.remove(&self.id).map_or((false, false), |h| (h.wrote, h.since != sweeps))
        };
        if wrote || spared {
            let _ = self.store.collect();
        }
        // A layer sweep may have spared a layer whose blob is gone already.
        if spared {
            self.store.freed();
        }
    }
}

/// The records of `images` by image: those with one identity together,
/// each image where its first record is, its records in containerd's
/// order of their names.
pub fn by_identity<'a>(images: impl IntoIterator<Item = &'a Image>) -> Vec<Vec<&'a Image>> {
    let mut groups: Vec<Vec<&Image>> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for image in images {
        match at.get(image.identity()) {
            Some(&g) => groups[g].push(image),
            None => {
                at.insert(image.identity(), groups.len());
                groups.push(vec![image]);
            }
        }
    }
    for g in &mut groups {
        g.sort_by_cached_key(|i| i.full_name());
    }
    groups
}

/// Every record of `image`'s identity in `images`, in containerd's order of
/// their names; `image` alone if it is not among them.
pub fn names_of<'a>(images: &'a [Image], image: &'a Image) -> Vec<&'a Image> {
    by_identity(images.iter().filter(|i| i.identity() == image.identity())).pop().unwrap_or_else(|| vec![image])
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

/// The OCI platform an image config names, as Docker reads it from a config
/// for a manifest its index lists without one.
pub(crate) fn config_platform_of(cfg: &Value) -> Value {
    let mut p = json!({"architecture": cfg["architecture"].as_str().unwrap_or_default(), "os": cfg["os"].as_str().unwrap_or_default()});
    for (key, field) in [("os.version", "os.version"), ("variant", "variant")] {
        if let Some(v) = cfg[field].as_str().filter(|v| !v.is_empty()) {
            p[key] = json!(v);
        }
    }
    p
}

/// A manifest's or index's media type: its own, else the one its index
/// lists, else the OCI type its shape implies.
pub(crate) fn media_type(m: &Value, listed_as: Option<&str>) -> String {
    m["mediaType"].as_str().or(listed_as).map(str::to_owned).unwrap_or_else(|| if m["manifests"].is_array() { OCI_INDEX } else { OCI_MANIFEST }.to_owned())
}

/// The entries of an index that are images, not attestations.
pub(crate) fn image_entries(index: &Value) -> impl Iterator<Item = &Value> {
    index["manifests"].as_array().into_iter().flatten().filter(|m| m["annotations"][REFERENCE_TYPE].as_str() != Some(ATTESTATION))
}

/// The image entries of an index for `platform`, by OS and architecture:
/// those every such CPU runs first, else as the index lists them.
fn platform_entries<'a>(index: &'a Value, platform: &Platform) -> Vec<&'a Value> {
    let mut entries: Vec<&Value> = image_entries(index)
        .filter(|m| m["platform"]["os"].as_str() == Some(platform.os.as_str()) && m["platform"]["architecture"].as_str() == Some(platform.architecture.as_str()))
        .collect();
    entries.sort_by_key(|m| !is_baseline(m["platform"]["variant"].as_str().unwrap_or_default()));
    entries
}

/// Whether every CPU of an architecture runs what is built for `variant`:
/// `linux/amd64/v3` or `linux/arm64/v9` ends on an older one at its first
/// new instruction.
pub(crate) fn is_baseline(variant: &str) -> bool {
    matches!(variant, "" | "v1" | "v8" | "8" | "v8.0")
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

/// See [`Lease::ingest`].
#[derive(Debug)]
pub struct Ingest<'a> {
    file: File,
    hasher: Sha256,
    tmp: PathBuf,
    lease: &'a Lease,
    written: u64,
}

impl Write for Ingest<'_> {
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

impl Ingest<'_> {
    /// Holds the blob and publishes it under its digest. Returns (digest, size).
    pub fn finish(mut self) -> io::Result<(String, u64)> {
        let digest = format!("sha256:{}", hex(&std::mem::take(&mut self.hasher).finalize()));
        self.file.sync_all()?;
        self.lease.hold(&digest);
        fs::rename(&self.tmp, self.lease.store.blob_path(&digest)?)?;
        Ok((digest, self.written))
    }

    /// Keeps nothing of what was written, and returns its digest.
    pub fn discard(mut self) -> String {
        format!("sha256:{}", hex(&std::mem::take(&mut self.hasher).finalize()))
    }
}

impl Drop for Ingest<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(bytes)))
}

/// The digest `hasher` has taken, as `sha256:HEX`.
pub(crate) fn digest_of(hasher: Sha256) -> String {
    format!("sha256:{}", hex(&hasher.finalize()))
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
    fn a_killed_daemons_half_written_blobs_are_cleared_and_the_store_stays() {
        let root = std::env::temp_dir().join(format!("ctrs-store-unfinished-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let mut kept = lease.ingest().unwrap();
        kept.write_all(b"whole").unwrap();
        let (kept, _) = kept.finish().unwrap();
        let mut load = lease.ingest().unwrap();
        load.write_all(b"half a layer").unwrap();
        let mut pull = lease.blob_writer(&format!("sha256:{}", "a".repeat(64))).unwrap();
        pull.write_all(b"half").unwrap();
        // Killed: neither writer gets to remove its file.
        std::mem::forget((load, pull));
        assert_eq!(store.clear_unfinished().unwrap(), 16);
        assert_eq!(fs::read_dir(root.join("tmp")).unwrap().count(), 0);
        assert_eq!(store.clear_unfinished().unwrap(), 0);
        assert!(store.has_blob(&kept, 5));
        fs::remove_dir_all(&root).unwrap();
    }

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
        assert!(store.lease().blob_writer(&path).is_err());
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

    /// A build's reference is kept with the manifest root it stored, in
    /// the order moby reports them, and goes when that root does.
    #[test]
    fn a_builds_ref_stays_with_its_root_and_goes_with_it() {
        let root = std::env::temp_dir().join(format!("ctrs-store-builds-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let digest = format!("sha256:{}", "4".repeat(64));
        assert!(store.builds(&digest).unwrap().is_empty());
        store.add_build(&digest, "refb", "2026-11-30T10:00:00Z").unwrap();
        store.add_build(&digest, "refa", "2026-11-30T09:00:00Z").unwrap();
        let got: Vec<_> = store.builds(&digest).unwrap().into_iter().collect();
        assert_eq!(got, vec![("refa".to_owned(), "2026-11-30T09:00:00Z".to_owned()), ("refb".to_owned(), "2026-11-30T10:00:00Z".to_owned())]);
        // A root the store no longer holds keeps no builds: anything a
        // collection frees is forgotten with it.
        let blob = b"x".to_vec();
        let other = sha256_digest(&blob);
        let lease = store.lease();
        let mut writer = lease.blob_writer(&other).unwrap();
        io::Write::write_all(&mut writer, &blob).unwrap();
        writer.finish().unwrap();
        assert!(!store.builds(&digest).unwrap().is_empty(), "the build stays while its root does");
        // The lease's end collects, freeing the blob and with it the builds.
        drop(lease);
        assert!(store.builds(&digest).unwrap().is_empty());
        fs::remove_dir_all(&root).unwrap();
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
    fn a_manifest_keeps_the_repositories_it_came_from_until_it_goes() {
        let root = std::env::temp_dir().join(format!("ctrs-store-sources-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (config, config_size) = put(br#"{"os":"linux","architecture":"arm64","config":{},"rootfs":{"type":"layers","diff_ids":[]}}"#);
        let manifest = json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": {"mediaType": IMAGE_CONFIGS[0], "digest": config, "size": config_size}, "layers": []});
        let (manifest, manifest_size) = put(&serde_json::to_vec(&manifest).unwrap());
        let absent = format!("sha256:{}", "a".repeat(64));
        let index = json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": [
            {"mediaType": OCI_MANIFEST, "digest": manifest, "size": manifest_size, "platform": {"os": "linux", "architecture": "arm64"}},
            {"mediaType": OCI_MANIFEST, "digest": absent, "size": 9, "platform": {"os": "linux", "architecture": "amd64"}}]});
        let (index, _) = put(&serde_json::to_vec(&index).unwrap());
        store.put_image(store.manifest_image("alpine:3.23".into(), &index, &manifest).unwrap().unwrap()).unwrap();
        drop(fixture);

        store.add_source(&index, &Reference::parse("alpine:3.23").unwrap()).unwrap();
        store.add_source(&manifest, &Reference::parse("localhost:5000/team/b:1").unwrap()).unwrap();
        store.add_source(&manifest, &Reference::parse("localhost:5001/team/a:1").unwrap()).unwrap();
        let labels = |d: &str| store.source_labels(d).unwrap().into_iter().collect::<Vec<_>>();
        let hub = ("containerd.io/distribution.source.docker.io".to_owned(), "library/alpine".to_owned());
        assert_eq!(labels(&index), std::slice::from_ref(&hub), "a pull labels its root");
        assert_eq!(labels(&manifest), [hub, ("containerd.io/distribution.source.localhost".to_owned(), "team/a,team/b".to_owned())], "and the manifest it fetched, which pushes label by host without the port");
        assert!(labels(&absent).is_empty(), "a manifest that is not here has none");

        store.remove_image("alpine:3.23").unwrap();
        assert!(labels(&index).is_empty() && labels(&manifest).is_empty(), "the labels go with the content");
        assert_eq!(source_host("[::1]:5000"), "::1");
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
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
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
        drop(fixture);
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

    /// An engine that took the first entry of an index for its platform
    /// pulled `amd64/v3` where a pull takes plain `amd64` now, and an
    /// archive may hold no more than the one either: what is here is the
    /// image, until the other is too.
    #[test]
    fn the_variant_that_is_here_is_the_image_until_the_baseline_is() {
        let root = std::env::temp_dir().join(format!("ctrs-store-variants-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let mut entries = Vec::new();
        let mut baselines = Vec::new();
        for (arch, newer, baseline) in [("amd64", "v3", ""), ("arm64", "v9", "v8")] {
            for variant in [newer, baseline] {
                let (config, _) = put(&serde_json::to_vec(&serde_json::json!({"os": "linux", "architecture": arch, "variant": variant, "config": {}})).unwrap());
                let layer = format!("layer-{arch}-{variant}").into_bytes();
                let m = serde_json::to_vec(&serde_json::json!({"schemaVersion": 2, "config": {"digest": config}, "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": sha256_digest(&layer), "size": layer.len()}]})).unwrap();
                entries.push(serde_json::json!({"digest": sha256_digest(&m), "size": m.len(), "platform": {"os": "linux", "architecture": arch, "variant": variant}}));
                if variant == newer {
                    (put(&layer), put(&m));
                } else {
                    baselines.push((layer, m));
                }
            }
        }
        let (index, _) = put(&serde_json::to_vec(&serde_json::json!({"schemaVersion": 2, "manifests": entries})).unwrap());
        let digest_of = |i: usize| entries[i]["digest"].as_str().unwrap().to_owned();
        let check = |at: usize, why: &str| {
            let image = store.root_image("app:latest".into(), &index).expect(why);
            let host = if Platform::host_linux().architecture == "amd64" { 0 } else { 2 };
            assert_eq!(image.digest, digest_of(host + at), "{why}");
            for (i, arch) in [(0, "amd64"), (2, "arm64")] {
                let theirs = store.platform_image(&image, &Platform { os: "linux".into(), architecture: arch.into() }).unwrap().expect(why);
                assert_eq!(theirs.digest, digest_of(i + at), "{arch}: {why}");
            }
        };
        check(0, "only the newer CPUs' variant is here");
        for (_, m) in &baselines {
            put(m);
        }
        check(0, "a baseline without its layer is not here");
        for (layer, _) in &baselines {
            put(layer);
        }
        check(1, "both are here");
        drop(fixture);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A record whose config and one layer are blobs in `store`, made from
    /// `content`: an image of its own, as a commit makes one.
    fn image_of(lease: &Lease, name: &str, content: &str) -> Image {
        let put = |bytes: &[u8]| {
            let mut w = lease.ingest().unwrap();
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
        let fixture = store.lease();
        let (old, new) = (image_of(&fixture, "app:v1", "old"), image_of(&fixture, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(new.clone()).unwrap();
        let dangling = store.find(&old.config_digest).unwrap().expect("the old image stays, by its id");
        assert!(dangling.is_dangling());
        assert_eq!(dangling.name, old.config_digest, "untagged, known by its id");
        assert_eq!(dangling.repo_digest(), None);
        assert_eq!((dangling.config_digest.as_str(), &dangling.layers), (old.config_digest.as_str(), &old.layers));
        assert_eq!(names(&store), ["app:v1".to_owned(), old.config_digest.clone()]);
        assert!(store.blobs_of(&old).iter().all(|d| store.blob_path(d).unwrap().is_file()), "its blobs stay with it");

        drop(fixture);
        store.remove_image(&dangling.name).unwrap();
        assert!(!store.blob_path(&old.config_digest).unwrap().is_file(), "removing it frees its blobs");
        assert!(store.blobs_of(&new).iter().all(|d| store.blob_path(d).unwrap().is_file()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_image_that_keeps_a_name_or_its_root_does_not_dangle() {
        let root = std::env::temp_dir().join(format!("ctrs-store-named-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let (old, new) = (image_of(&fixture, "app:v1", "old"), image_of(&fixture, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(old.tagged("app:keep".into())).unwrap();
        store.put_image(new.clone()).unwrap();
        assert_eq!(names(&store), ["app:keep", "app:v1"], "another name keeps the old image");

        let index = format!("sha256:{}", "1".repeat(64));
        let (amd64, arm64) = (image_of(&fixture, "alpine:3.21", "amd64"), image_of(&fixture, "alpine:3.21", "arm64"));
        store.put_image(Image { root: Some(index.clone()), ..amd64 }).unwrap();
        store.put_image(Image { root: Some(index.clone()), ..arm64.clone() }).unwrap();
        assert_eq!(names(&store), ["alpine:3.21", "app:keep", "app:v1"], "two platforms of one index are one image");

        store.put_image(new).unwrap();
        assert_eq!(names(&store), ["alpine:3.21", "app:keep", "app:v1"], "the same image under its name again");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_name_given_to_a_dangling_image_takes_it_back() {
        let root = std::env::temp_dir().join(format!("ctrs-store-retag-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let (old, new) = (image_of(&fixture, "app:v1", "old"), image_of(&fixture, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(new.clone()).unwrap();
        let dangling = store.find(&old.config_digest).unwrap().unwrap();
        store.put_image(dangling.tagged("app:back".into())).unwrap();
        assert_eq!(names(&store), ["app:back", "app:v1"]);

        store.put_image(image_of(&fixture, "app:v1", "newer")).unwrap();
        assert_eq!(names(&store), ["app:back", "app:v1", new.config_digest.as_str()]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_forgets_the_image_its_tag_held_and_rmi_force_keeps_it() {
        let root = std::env::temp_dir().join(format!("ctrs-store-forget-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let (old, new) = (image_of(&fixture, "app:v1", "old"), image_of(&fixture, "app:v1", "new"));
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

    /// A prune looked at who uses an image and then removed it by its name,
    /// which a tag had given to another image that a container ran.
    #[test]
    fn an_image_that_was_looked_at_goes_only_if_it_is_still_that_one_and_unused() {
        let root = std::env::temp_dir().join(format!("ctrs-store-same-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let (old, new) = (image_of(&fixture, "app:v1", "old"), image_of(&fixture, "app:v1", "new"));
        store.put_image(old.clone()).unwrap();
        store.put_image(new.clone()).unwrap();
        assert_eq!(store.remove_same(&old, || false).unwrap(), None, "its name is another's");
        assert_eq!(store.untag_same(&old).unwrap(), None);
        assert_eq!(names(&store), ["app:v1", old.config_digest.as_str()]);

        store.put_image(new.tagged("app:v2".into())).unwrap();
        assert!(store.remove_same(&new, || true).unwrap().is_some(), "a container keeps its image, not each name");
        let last = new.tagged("app:v2".into());
        assert_eq!(store.remove_same(&last, || true).unwrap(), None);
        assert!(store.has(&new).unwrap());
        assert!(store.remove_same(&last, || false).unwrap().is_some());
        assert!(!store.has(&new).unwrap() && store.has(&old).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }

    fn present(store: &Store, digest: &str) -> bool {
        store.blob_path(digest).unwrap().is_file()
    }

    #[test]
    fn a_blob_a_pull_and_a_build_found_survives_the_image_it_came_from_being_dropped() {
        let root = std::env::temp_dir().join(format!("ctrs-store-lease-race-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let old = image_of(&fixture, "app:v1", "old");
        store.put_image(old.clone()).unwrap();
        drop(fixture);
        let shared = old.layers[0].clone();

        let pull = store.lease();
        assert!(pull.has_blob(&shared.digest, shared.size), "the pull finds the layer and skips its download");
        let build = store.lease();
        assert!(build.has(&shared.digest), "the build mirror answers BuildKit's HEAD for it, so BuildKit skips its upload");

        let fixture = store.lease();
        let rebuilt = image_of(&fixture, "app:v1", "rebuilt");
        store.name_image(rebuilt, Previous::Forgotten).unwrap();
        drop(fixture);
        assert!(present(&store, &shared.digest), "the pull and the build still hold it");
        assert!(!present(&store, &old.config_digest), "what nothing holds goes");

        let mut built = image_of(&build, "b1:latest", "built");
        built.layers.push(shared.clone());
        store.put_image(built).unwrap();
        let mut pulled = image_of(&pull, "base:1", "base");
        pulled.layers.push(shared.clone());
        store.put_image(pulled).unwrap();
        drop((pull, build));
        assert!(present(&store, &shared.digest), "their records keep it now");

        store.remove_image("b1:latest").unwrap();
        store.remove_image("base:1").unwrap();
        assert!(!present(&store, &shared.digest), "and the last of them frees it");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn repeated_rebuilds_keep_the_store_bounded() {
        let root = std::env::temp_dir().join(format!("ctrs-store-rebuild-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let base = image_of(&fixture, "base:1", "base");
        store.put_image(base.clone()).unwrap();
        drop(fixture);
        let blobs = || fs::read_dir(root.join("blobs/sha256")).unwrap().count();
        let mut counts = Vec::new();
        for n in 0..10 {
            let build = store.lease();
            assert!(build.has_blob(&base.layers[0].digest, base.layers[0].size));
            let mut built = image_of(&build, "app:v1", &format!("build {n}"));
            built.layers.insert(0, base.layers[0].clone());
            store.name_image(built, Previous::Forgotten).unwrap();
            drop(build);
            counts.push(blobs());
        }
        assert_eq!(counts, [4; 10], "the base's layer and config, and the newest build's");
        assert_eq!(names(&store), ["app:v1", "base:1"]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// `docker tag a b` as `docker rmi a` runs: one or the other, never a
    /// `b` whose blobs are gone.
    #[test]
    fn an_image_removed_while_it_is_held_is_whole_or_not_found() {
        let root = std::env::temp_dir().join(format!("ctrs-store-hold-image-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        for removed_at in 0..3 {
            let made = store.lease();
            store.put_image(image_of(&made, "a:1", "a")).unwrap();
            drop(made);
            let lease = store.lease();
            let mut looked = 0;
            let held = lease.hold_image(|| {
                let found = store.find("a:1").unwrap().ok_or("no such image");
                // Removed right after the first look, the second, or later.
                if looked == removed_at {
                    store.remove_image("a:1").unwrap();
                }
                looked += 1;
                found
            });
            assert_eq!(held.is_ok(), removed_at > 0, "removed after look {removed_at}");
            if let Ok(image) = held {
                store.remove_image("a:1").unwrap();
                store.put_image(image.tagged("b:1".into())).unwrap();
                drop(lease);
                assert!(store.blobs_of(&image).iter().all(|d| present(&store, d)), "the new name lost its content");
                store.remove_image("b:1").unwrap();
            }
        }
        assert_eq!(fs::read_dir(root.join("blobs/sha256")).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lease_dropped_before_any_record_names_its_blobs_frees_them() {
        let root = std::env::temp_dir().join(format!("ctrs-store-abandon-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let lease = store.lease();
        let partial = image_of(&lease, "never:1", "partial");
        assert!(store.blobs_of(&partial).iter().all(|d| present(&store, d)));
        drop(lease);
        assert!(store.blobs_of(&partial).iter().all(|d| !present(&store, d)), "a failed pull or build leaves nothing");
        fs::remove_dir_all(&root).unwrap();
    }

    /// CTRS-262: what is made from the blobs outside the store, the layers
    /// unpacked in the guest, goes by the same holds. While a sweep decides,
    /// nobody can come to rely on a digest it was not told of.
    #[test]
    fn a_sweep_is_told_every_held_digest_and_no_hold_starts_during_it() {
        let root = std::env::temp_dir().join(format!("ctrs-store-kept-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let named = image_of(&fixture, "app:v1", "named");
        store.put_image(named.clone()).unwrap();
        drop(fixture);
        let pull = store.lease();
        let pulled = image_of(&pull, "app:v2", "pulled");
        let late = format!("sha256:{}", "9".repeat(64));

        let (starting, started) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let holder = store.with_kept(|kept| {
                assert!(kept.contains(&named.layers[0].digest), "an image's layer");
                assert!(kept.contains(&pulled.layers[0].digest), "the layer of a pull with no record yet");
                assert!(!kept.contains(&late));
                let holder = s.spawn(|| {
                    starting.send(()).unwrap();
                    pull.hold(&late);
                });
                started.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert!(!holder.is_finished(), "a hold began while the sweep ran, which was not told of it");
                holder
            });
            holder.unwrap().join().unwrap();
        });
        assert!(store.with_kept(|kept| kept.contains(&late)).unwrap());
        drop(pull);
        assert!(!store.with_kept(|kept| kept.contains(&late) || kept.contains(&pulled.layers[0].digest)).unwrap(), "a pull that ends without a record holds nothing");

        fs::write(root.join("images.json"), b"not json").unwrap();
        assert!(store.with_kept(|_| panic!("a sweep ran without the images")).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Whoever frees layers hears of each change that may leave one unused:
    /// blobs that went, and the end of a lease a sweep had to spare them for.
    #[test]
    fn freed_blobs_and_a_lease_a_sweep_spared_are_announced() {
        let root = std::env::temp_dir().join(format!("ctrs-store-freed-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let heard = Arc::new(AtomicU64::new(0));
        let hearing = heard.clone();
        store.on_freed(move || {
            hearing.fetch_add(1, Ordering::SeqCst);
        });
        let heard = || heard.swap(0, Ordering::SeqCst);
        let fixture = store.lease();
        let (one, other) = (image_of(&fixture, "app:v1", "one"), image_of(&fixture, "app:v2", "other"));
        store.put_image(one.clone()).unwrap();
        store.put_image(one.tagged("app:again".into())).unwrap();
        store.put_image(other).unwrap();
        drop(fixture);
        assert_eq!(heard(), 0, "every blob has its record");

        store.remove_image("app:again").unwrap();
        assert_eq!(heard(), 0, "another name still has the image");
        store.remove_image("app:v1").unwrap();
        assert_eq!(heard(), 1);

        let create = store.lease();
        create.hold(&one.layers[0].digest);
        drop(create);
        assert_eq!(heard(), 0, "a create no sweep ran beside costs none");
        let create = store.lease();
        create.hold(&one.layers[0].digest);
        store.with_kept(|_| ()).unwrap();
        drop(create);
        assert_eq!(heard(), 1, "the sweep spared a layer for this create, which may have failed");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_unreadable_manifest_stops_the_collection_and_other_files_stay() {
        let root = std::env::temp_dir().join(format!("ctrs-store-unreadable-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let orphan = image_of(&fixture, "orphan:1", "orphan");
        let (bad_root, _) = {
            let mut w = fixture.ingest().unwrap();
            w.write_all(b"not a manifest").unwrap();
            w.finish().unwrap()
        };
        store.put_image(Image { root: Some(bad_root), ..image_of(&fixture, "app:1", "app") }).unwrap();
        fs::write(root.join("blobs/sha256/not-a-digest"), b"x").unwrap();
        drop(fixture);
        assert_eq!(store.collect().map_err(|e| e.kind()), Err(io::ErrorKind::InvalidData));
        assert!(present(&store, &orphan.config_digest), "nothing is freed when a record's blobs cannot all be known");

        store.remove_image("app:1").unwrap();
        assert!(!present(&store, &orphan.config_digest));
        assert!(root.join("blobs/sha256/not-a-digest").is_file(), "a file that is not a blob stays");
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

    #[test]
    fn the_names_of_one_image_are_read_together_in_containerds_order() {
        let h = |c: char| format!("sha256:{}", c.to_string().repeat(64));
        let pulled = Image {
            name: "alpine:3.22".into(),
            digest: h('m'),
            index_digest: Some(h('i')),
            config_digest: h('c'),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: Some(h('i')),
        };
        let committed = Image { name: "app:1".into(), digest: h('a'), index_digest: None, config_digest: h('a'), root: None, ..pulled.clone() };
        let records = vec![
            pulled.tagged("localhost:5000/q:1".into()),
            committed.clone(),
            pulled.clone(),
            pulled.tagged("c1/tagged:1".into()),
            committed.tagged("app:2".into()),
            committed.untagged(),
        ];
        let names = |g: &[&Image]| g.iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        let groups = by_identity(&records);
        assert_eq!(groups.len(), 2, "one image per root, or per config without one");
        assert_eq!(names(&groups[0]), ["c1/tagged:1", "alpine:3.22", "localhost:5000/q:1"], "by full name: docker.io/c1, docker.io/library, localhost:5000");
        assert_eq!(names(&groups[1]), ["app:1", "app:2", h('a').as_str()]);
        assert_eq!(names(&names_of(&records, &records[0])), names(&groups[0]));

        let digests: Vec<Option<String>> = groups[0].iter().map(|i| i.name_digest()).collect();
        assert_eq!(digests, [Some(format!("c1/tagged@{}", h('i'))), Some(format!("alpine@{}", h('i'))), Some(format!("localhost:5000/q@{}", h('i')))]);
        assert_eq!(groups[0][0].repo_digest(), None, "a tag into another repository has no registry digest until a push");
        assert_eq!(groups[1].iter().map(|i| i.name_digest()).collect::<Vec<_>>(), [None, None, None], "a commit keeps no manifest to name");
    }

    #[test]
    fn an_images_manifests_count_what_is_here_as_dockers_store_does() {
        let root = std::env::temp_dir().join(format!("ctrs-store-summary-test-{}", std::process::id()));
        let store = Store::open(&root).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (config, config_size) = put(&serde_json::to_vec(&json!({"os": "linux", "architecture": "arm64", "variant": "v8", "config": {}})).unwrap());
        let (layer, layer_size) = put(b"layer");
        let m = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": {"mediaType": IMAGE_CONFIGS[0], "digest": config, "size": config_size}, "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer, "size": layer_size}]})).unwrap();
        let (manifest, manifest_size) = put(&m);
        let absent = format!("sha256:{}", "e".repeat(64));
        let attestation = format!("sha256:{}", "f".repeat(64));
        let entries = json!([
            {"mediaType": OCI_MANIFEST, "digest": absent, "size": 500, "platform": {"os": "linux", "architecture": "amd64"}},
            {"mediaType": OCI_MANIFEST, "digest": manifest, "size": manifest_size},
            {"mediaType": OCI_MANIFEST, "digest": attestation, "size": 800, "annotations": {"vnd.docker.reference.type": ATTESTATION, "vnd.docker.reference.digest": manifest}},
        ]);
        let (index, index_size) = put(&serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": entries})).unwrap());
        let image = store.manifest_image("app:1".into(), &index, &manifest).unwrap().unwrap();

        let summaries = store.manifest_summaries(&image);
        assert_eq!(summaries.iter().map(|m| m.digest.as_str()).collect::<Vec<_>>(), [absent.as_str(), manifest.as_str(), attestation.as_str()], "in index order");
        let (amd64, here, att) = (&summaries[0], &summaries[1], &summaries[2]);
        assert_eq!((amd64.available, amd64.content), (false, 0));
        assert_eq!(amd64.kind, ManifestKind::Image { platform: json!({"os": "linux", "architecture": "amd64"}), config: String::new(), layers: Vec::new() });
        assert_eq!((here.available, here.content), (true, manifest_size + config_size + layer_size));
        assert_eq!(here.kind, ManifestKind::Image { platform: json!({"os": "linux", "architecture": "arm64", "variant": "v8"}), config: config.clone(), layers: vec![layer.clone()] }, "a platform its index does not name comes from its config");
        assert_eq!((att.available, att.content, &att.kind), (false, 0, &ManifestKind::Attestation { of: manifest.clone() }));
        assert_eq!(store.inspect_size(&image), index_size + manifest_size + config_size + layer_size, "the index, then the image's own manifest, config and layers");
        assert_eq!(store.inspect_size(&image.tagged("other/app:1".into())), store.inspect_size(&image), "a tag in another repository is the same image");

        let committed = Image { name: "app:2".into(), digest: config.clone(), index_digest: None, root: None, ..image.clone() };
        let pushed = crate::registry::record_manifest(&store, &committed).unwrap();
        let [record] = &store.manifest_summaries(&committed)[..] else { panic!("one manifest for an image without a root") };
        assert_eq!((record.digest.as_str(), record.descriptor["size"].as_u64()), (sha256_digest(&pushed).as_str(), Some(pushed.len() as u64)), "the manifest a push of it sends");
        assert_eq!((record.available, record.content), (true, pushed.len() as u64 + config_size + layer_size));
        assert_eq!(store.inspect_size(&committed), record.content);
        assert_eq!(store.root_descriptor(&image), Some(json!({"mediaType": OCI_INDEX, "digest": index, "size": index_size})), "the root, as containerd's image target");
        assert_eq!(store.root_descriptor(&committed), Some(record.descriptor.clone()), "without a root, the manifest a push sends");
        drop(fixture);
        fs::remove_dir_all(&root).unwrap();
    }
}
