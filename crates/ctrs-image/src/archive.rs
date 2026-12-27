//! `docker load` and `docker save`: image tarballs in Docker's format
//! (`manifest.json` naming a config and layer files per image), which is
//! also what `docker buildx build --load` produces, and OCI image layouts
//! (`index.json` naming the root), which BuildKit's oci exporter and
//! Docker's containerd store write. A root is kept whole, every platform
//! and attestation, and saved again as it came. Archives are streamed:
//! each file goes straight into the blob store as it is read.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::reference::Reference;
use crate::store::{Image, Layer, Lease, ManifestKind, ManifestSummary, OCI_CONFIG, OCI_INDEX, OCI_MANIFEST, RunConfig, Store};

/// The annotation containerd gives a referrer's descriptor: the digest of
/// the manifest it refers to.
const SUBJECT: &str = "io.containerd.manifest.subject";

/// Largest JSON file kept in memory while reading an archive.
const MAX_JSON: u64 = 4 << 20;
/// Largest single blob kept while reading an archive; the guest caps
/// expansion, the host store must cap ingest or a crafted archive fills the
/// disk (the blob digest only covers bytes already written).
const MAX_BLOB: u64 = 64 << 30;
/// Largest whole archive kept while reading: a crafted tar of many sub-cap
/// blobs would otherwise fill the disk. Fails closed past the budget.
const MAX_TOTAL: u64 = 64 << 30;

/// A reader that fails once more than `left` bytes have come through.
struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > self.left {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "archive member exceeds the size limit"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Why [`ingest_tar`] kept no layer.
#[derive(Debug)]
pub enum IngestError {
    /// Reading the input or writing the store failed.
    Io(io::Error),
    /// The input is not a whole tar: the digest of all of it, which Docker
    /// names the layer by, and why.
    NotATar { digest: String, why: io::Error },
}

impl From<io::Error> for IngestError {
    fn from(e: io::Error) -> Self {
        IngestError::Io(e)
    }
}

/// Reads `src` as a tar, as `docker import` unpacks its layer, writing
/// each byte it reads to `out` too: an archive that is not one, or that
/// ends early, is refused, named by the digest of every byte `src` had.
/// Returns the digest of the tar, the layer's diff ID.
pub fn read_tar(src: impl Read, out: impl Write) -> Result<String, IngestError> {
    struct Tee<R, W> {
        src: R,
        out: W,
        digest: Sha256,
        ended: bool,
        broken: bool,
    }
    impl<R: Read, W: Write> Read for Tee<R, W> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.src.read(buf).inspect_err(|_| self.broken = true)?;
            self.ended |= n == 0 && !buf.is_empty();
            self.digest.update(&buf[..n]);
            self.out.write_all(&buf[..n]).inspect_err(|_| self.broken = true)?;
            Ok(n)
        }
    }
    let mut tee = Tee { src: Capped { inner: src, left: MAX_BLOB }, out, digest: Sha256::new(), ended: false, broken: false };
    let checked = (|| -> io::Result<()> {
        let mut archive = tar::Archive::new(&mut tee);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let size = entry.size();
            if io::copy(&mut entry, &mut io::sink())? != size {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
            }
        }
        Ok(())
    })();
    if let Err(e) = checked {
        let why = match (tee.broken, tee.ended) {
            (true, _) => return Err(IngestError::Io(e)),
            (false, true) => io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"),
            (false, false) => io::Error::new(io::ErrorKind::InvalidData, "invalid tar header"),
        };
        io::copy(&mut tee, &mut io::sink())?;
        return Err(IngestError::NotATar { digest: crate::store::digest_of(tee.digest), why });
    }
    io::copy(&mut tee, &mut io::sink())?;
    Ok(crate::store::digest_of(tee.digest))
}

/// Reads `src` as [`read_tar`] does and writes it to `out` gzipped, as the
/// layer the engine makes of a tar, which it can always unpack again: it
/// refuses a layer that expands past [`ctrs_proto::expansion_cap`], so one
/// that shrinks further (a sparse file of some GiB is all zeros) is filled up
/// with a second gzip member that holds nothing.
pub fn gzip_layer(src: impl Read, out: impl Write) -> Result<String, IngestError> {
    let (mut src, out) = (Counted { inner: src, bytes: 0 }, Counted { inner: out, bytes: 0 });
    let mut gz = flate2::write::GzEncoder::new(out, flate2::Compression::default());
    let diff_id = read_tar(&mut src, &mut gz)?;
    let mut out = gz.finish()?;
    fill_up(src.bytes, out.bytes, &mut out)?;
    out.flush()?;
    Ok(diff_id)
}

/// What an empty gzip member is made of: its header, deflate blocks stored
/// with no bytes in them, as many as wanted, the last one and the trailer.
const EMPTY_MEMBER: ([u8; 10], [u8; 5], [u8; 13]) = ([0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff], [0, 0, 0, 0xff, 0xff], [1, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0]);

fn fill_up(expanded: u64, compressed: u64, mut out: impl Write) -> io::Result<()> {
    if expanded <= ctrs_proto::expansion_cap(compressed) {
        return Ok(());
    }
    let (head, block, tail) = EMPTY_MEMBER;
    const STEP: u64 = 1 << 16;
    let mut blocks = STEP;
    let size = |blocks: u64| compressed + (head.len() + tail.len()) as u64 + blocks * block.len() as u64;
    while expanded > ctrs_proto::expansion_cap(size(blocks)) && size(blocks) < expanded {
        blocks += STEP;
    }
    out.write_all(&head)?;
    io::copy(&mut io::Read::take(Repeated { block, at: 0 }, blocks * block.len() as u64), &mut out)?;
    out.write_all(&tail)
}

struct Repeated {
    block: [u8; 5],
    at: usize,
}

impl Read for Repeated {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        for b in &mut *buf {
            *b = self.block[self.at];
            self.at = (self.at + 1) % self.block.len();
        }
        Ok(buf.len())
    }
}

/// How many bytes went through.
struct Counted<T> {
    inner: T,
    bytes: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Reads an archive into the store. Returns the images it named. An input
/// that ends inside the tar fails with `unexpected EOF`, and one with no
/// manifest with `unrecognized image format`, Docker's words for both.
///
/// What the load wrote is held until its images are recorded; whatever no
/// image record names then, after a failure too, is collected, so a
/// crafted archive cannot park up to MAX_TOTAL bytes in the store by
/// failing late.
pub fn load(store: &Store, archive: impl Read) -> io::Result<Vec<Image>> {
    load_selected(store, archive, None)
}

/// Reads an archive into the store as [`load`] does, keeping the platforms
/// `want` picks—`docker load --platform`. The manifest those platforms name
/// is the image's root, as a save of one platform names it, and whatever no
/// record reaches is collected; an archive that provides none of them
/// records nothing.
pub fn load_selected(store: &Store, archive: impl Read, want: Option<&dyn Fn(&Value) -> bool>) -> io::Result<Vec<Image>> {
    struct Ends<R> {
        inner: R,
        ended: bool,
    }
    impl<R: Read> Read for Ends<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.ended |= n == 0 && !buf.is_empty();
            Ok(n)
        }
    }
    let lease = store.lease();
    let mut loaded: Vec<Image> = Vec::new();
    let mut input = Ends { inner: archive, ended: false };
    let result = load_inner(&lease, &mut input, want, &mut loaded);
    result.map(|()| loaded).map_err(|e| match e.kind() {
        io::ErrorKind::Other | io::ErrorKind::UnexpectedEof if input.ended => io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"),
        _ => e,
    })
}

/// The load itself: read every regular file into the store, then verify the
/// manifest and record its images.
fn load_inner(lease: &Lease, archive: impl Read, want: Option<&dyn Fn(&Value) -> bool>, loaded: &mut Vec<Image>) -> io::Result<()> {
    let store = lease.store();
    let mut total: u64 = 0;
    let mut tar = tar::Archive::new(archive);
    // Archive path → blob digest and size, for every regular file.
    let mut files: HashMap<String, (String, u64)> = HashMap::new();
    let mut manifest: Option<Vec<u8>> = None;
    let mut oci_index: Option<Vec<u8>> = None;
    for entry in tar.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.to_string_lossy().trim_start_matches("./").to_owned();
        if path == "manifest.json" || path == "index.json" {
            let mut buf = Vec::new();
            (&mut entry).take(MAX_JSON).read_to_end(&mut buf)?;
            if path == "manifest.json" {
                manifest = Some(buf);
            } else {
                oci_index = Some(buf);
            }
            continue;
        }
        // Every other file is kept, `.json` ones too: in the classic layout
        // (podman save, older docker save) the image config is a top-level
        // `<hex>.json`. Files no image names are collected after the load.
        if total >= MAX_TOTAL {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "archive exceeds the total size limit"));
        }
        let mut w = lease.ingest()?;
        io::copy(&mut Capped { inner: &mut entry, left: MAX_BLOB.min(MAX_TOTAL - total) }, &mut w)?;
        let (digest, size) = w.finish()?;
        total += size;
        files.insert(path, (digest, size));
    }
    // Docker's containerd store names every platform and attestation in
    // index.json and only the host platform in manifest.json.
    let roots = match &oci_index {
        Some(bytes) => oci_roots(store, bytes, want)?,
        None => Vec::new(),
    };
    let Some(manifest) = manifest else {
        if roots.is_empty() && want.is_none() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unrecognized image format"));
        }
        for root in roots {
            let name = root.name.unwrap_or_else(|| root.image.config_digest.clone());
            let image = Image { name, ..root.image };
            store.put_image(image.clone())?;
            loaded.push(image);
        }
        return Ok(());
    };
    let entries: Vec<Value> = serde_json::from_slice(&manifest).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("manifest.json: {e}")))?;
    let lookup = |p: &str| files.get(p.trim_start_matches("./")).cloned().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("archive is missing {p}")));
    for m in &entries {
        let (config_digest, _) = lookup(m["Config"].as_str().unwrap_or_default())?;
        let names: Vec<String> = m["RepoTags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|t| Reference::parse(t).map(|r| r.short()).unwrap_or_else(|_| t.to_owned()))
            .collect();
        // An untagged image is known by its id.
        let names = if names.is_empty() { vec![config_digest.clone()] } else { names };
        // A name index.json gives too is that root's, whichever platform
        // manifest.json describes (docker save names only the saving host's):
        // containerd's import reads an OCI layout's index.json alone.
        let mut rest = Vec::new();
        for name in names {
            match roots.iter().find(|r| r.name.as_deref() == Some(name.as_str())) {
                Some(r) => {
                    let image = Image { name, ..r.image.clone() };
                    store.put_image(image.clone())?;
                    loaded.push(image);
                }
                None => rest.push(name),
            }
        }
        if rest.is_empty() {
            continue;
        }
        let config: Value = serde_json::from_slice(&store.read_config(&config_digest)?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("image config: {e}")))?;
        // A load of a platform records that platform alone: another's entry
        // is no image here.
        if let Some(want) = want
            && !want(&crate::store::config_platform_of(&config))
        {
            continue;
        }
        let mut layers = Vec::new();
        for l in m["Layers"].as_array().into_iter().flatten() {
            let (digest, size) = lookup(l.as_str().unwrap_or_default())?;
            let media_type = media_type_of(&store.blob_path(&digest)?)?;
            layers.push(Layer { digest, size, media_type: media_type.to_owned() });
        }
        check_layers(store, &config, &layers)?;
        let root = roots.iter().find(|r| r.image.config_digest == config_digest);
        for name in rest {
            let image = match root {
                Some(r) => Image { name, ..r.image.clone() },
                None => from_config(name, &config_digest, &config, layers.clone())?,
            };
            store.put_image(image.clone())?;
            loaded.push(image);
        }
    }
    Ok(())
}

/// Fails, as Docker's load does, when the layers of a classic archive are not
/// those its config names: nothing else in the archive gives their digests,
/// so a damaged one was loaded and run as it was. The config names the tar of
/// a compressed layer, which is decompressed here for its digest.
fn check_layers(store: &Store, config: &Value, layers: &[Layer]) -> io::Result<()> {
    let Some(diff_ids) = config["rootfs"]["diff_ids"].as_array() else { return Ok(()) };
    if diff_ids.len() != layers.len() {
        return Err(invalid(format!("invalid manifest, layers length mismatch: expected {}, got {}", layers.len(), diff_ids.len())));
    }
    for (i, (expected, layer)) in diff_ids.iter().zip(layers).enumerate() {
        let expected = expected.as_str().unwrap_or_default();
        let actual = diff_id(store, layer).map_err(|e| io::Error::new(e.kind(), format!("layer {i}: {e}")))?;
        if actual != expected {
            return Err(invalid(format!("invalid diffID for layer {i}: expected {expected:?}, got {actual:?}")));
        }
    }
    Ok(())
}

/// The digest of a layer's tar.
fn diff_id(store: &Store, layer: &Layer) -> io::Result<String> {
    if layer.media_type.ends_with(".tar") {
        return Ok(layer.digest.clone());
    }
    let blob = io::BufReader::with_capacity(256 << 10, std::fs::File::open(store.blob_path(&layer.digest)?)?);
    let tar: Box<dyn Read> = if layer.media_type.ends_with("zstd") { Box::new(ctrs_zstd::Decoder::new(blob)?) } else { Box::new(flate2::bufread::MultiGzDecoder::new(blob)) };
    let (mut tar, mut digest, mut buf) = (Capped { inner: tar, left: MAX_BLOB }, Sha256::new(), vec![0; 256 << 10]);
    loop {
        match tar.read(&mut buf) {
            Ok(0) => return Ok(crate::store::digest_of(digest)),
            Ok(n) => digest.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// One root an OCI layout's index.json names: the record for its platform
/// manifest, and the name the root carries.
struct OciRoot {
    image: Image,
    name: Option<String>,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// The roots index.json names, each with the record for this machine's
/// platform, or its first one. Every platform and attestation stays in the
/// store with the root. A load of a platform takes that platform's manifest
/// as the root, as a save of one platform names it, and names no root whose
/// platform is not there.
fn oci_roots(store: &Store, index_json: &[u8], want: Option<&dyn Fn(&Value) -> bool>) -> io::Result<Vec<OciRoot>> {
    let index: Value = serde_json::from_slice(index_json).map_err(|e| invalid(format!("index.json: {e}")))?;
    let mut roots = Vec::new();
    let mut referrers: std::collections::BTreeMap<&str, std::collections::BTreeSet<String>> = std::collections::BTreeMap::new();
    for root in index["manifests"].as_array().into_iter().flatten() {
        let digest = root["digest"].as_str().ok_or_else(|| invalid("index.json: a manifest without a digest"))?;
        // A referrer is no image: containerd's import keeps it with its subject.
        if let Some(subject) = root["annotations"][SUBJECT].as_str() {
            if store.blob_path(digest)?.is_file() {
                referrers.entry(subject).or_default().insert(digest.to_owned());
            }
            continue;
        }
        let name = root["annotations"]["io.containerd.image.name"].as_str().and_then(|n| Reference::parse(n).ok()).map(|r| r.short());
        // The descriptor's own annotations stay with the root; its names
        // are the records'.
        let kept: std::collections::BTreeMap<String, String> = root["annotations"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| *k != "io.containerd.image.name" && *k != "org.opencontainers.image.ref.name")
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect();
        let root = match want {
            None => digest.to_owned(),
            Some(want) => match chosen_manifest(store, digest, want)? {
                Some(chosen) => chosen,
                None => continue,
            },
        };
        let digest = root.as_str();
        if !store.blob_path(digest)?.is_file() {
            return Err(invalid(format!("archive is missing {digest}")));
        }
        let content = store.read_manifest(digest)?;
        if crate::store::image_entries(&content).any(|m| m["manifests"].is_array() || m["mediaType"].as_str().is_some_and(|t| t.contains("index") || t.contains("manifest.list"))) {
            return Err(invalid(format!("index {digest} nests another index, which ctrs does not load")));
        }
        let image = store.root_image(String::new(), digest).map_err(|e| match want {
            Some(_) => invalid(format!("requested platform(s) found, but some content is missing: {e}")),
            None => invalid(format!("archive root {digest}: {e}")),
        })?;
        store.annotate_root(digest, kept)?;
        roots.push(OciRoot { image, name });
    }
    for (subject, of) in referrers {
        store.add_referrers(subject, of)?;
    }
    Ok(roots)
}

/// The manifest of a root `root` names for a platform `want` picks: the root
/// itself when it is a manifest for it, else the first image manifest its
/// index lists for one; None when it names no such platform.
fn chosen_manifest(store: &Store, root: &str, want: &dyn Fn(&Value) -> bool) -> io::Result<Option<String>> {
    let m = store.read_manifest(root)?;
    if m["manifests"].is_null() {
        let config = m["config"]["digest"].as_str().unwrap_or_default();
        let platform = store.read_config(config).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|cfg| crate::store::config_platform_of(&cfg)).unwrap_or(Value::Null);
        return Ok(want(&platform).then(|| root.to_owned()));
    }
    for entry in crate::store::image_entries(&m) {
        if want(&store.listed_platform(entry)) {
            return Ok(entry["digest"].as_str().map(str::to_owned));
        }
    }
    Ok(None)
}

/// Which platforms of an image a saved archive holds.
pub enum SavePlatforms<'a> {
    /// Every platform and attestation the image's root reaches, as the store
    /// has them.
    All,
    /// The ones `want` picks, as `docker save --platform` asks. `single` is
    /// the request that named one platform: its manifest is then the
    /// archive's root, as moby's exporter writes one (`index.json` names the
    /// manifest, not the index).
    Only { want: &'a dyn Fn(&Value) -> bool, single: bool },
}

impl std::fmt::Debug for SavePlatforms<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SavePlatforms::All => f.write_str("All"),
            SavePlatforms::Only { single, .. } => f.debug_struct("Only").field("single", single).finish(),
        }
    }
}

/// Writes `images` as one archive `docker load` reads back: Docker's
/// `manifest.json` for each image's platform and, for images kept with
/// their root, an OCI layout whose `index.json` names that root, with
/// every blob it reaches that the store has, as Docker's containerd store
/// writes it.
pub fn save(store: &Store, images: &[Image], out: impl Write) -> io::Result<()> {
    save_selected(store, images, SavePlatforms::All, out)
}

/// Writes `images` as [`save`] does, holding the platforms `platforms`
/// picks: only their manifests, configs and layers, as moby's `ExportImage`
/// narrows an archive with containerd's `archive.WithPlatform`.
pub fn save_selected(store: &Store, images: &[Image], platforms: SavePlatforms<'_>, out: impl Write) -> io::Result<()> {
    let mut tar = tar::Builder::new(out);
    let mut written: Vec<String> = Vec::new();
    let mut manifest = Vec::new();
    let mut index = Vec::new();
    let mut referrers = std::collections::BTreeMap::new();
    let blob = |d: &str| format!("blobs/sha256/{}", d.strip_prefix("sha256:").unwrap_or(d));
    let exported = images.iter().map(|i| export_of(store, i, &platforms)).collect::<io::Result<Vec<Exported>>>()?;
    for e in &exported {
        for d in &e.blobs {
            if !written.contains(d) && store.blob_path(d)?.is_file() {
                written.push(d.clone());
            }
        }
        if let Some(descriptor) = &e.descriptor {
            index.push(descriptor.clone());
        }
        for root in &e.roots {
            for (subject, referrer) in store.root_referrers(root)? {
                referrers.insert(referrer.clone(), referrer_entry(store, &subject, &referrer)?);
            }
        }
    }
    index.extend(referrers.into_values());
    // Images that share a config are one entry with several tags.
    let mut by_config: Vec<(&str, &[Layer], Vec<String>)> = Vec::new();
    for e in &exported {
        let Some((config, layers, tags)) = &e.legacy else { continue };
        match by_config.iter_mut().find(|(first, _, _)| *first == config.as_str()) {
            Some((_, _, held)) => held.extend(tags.iter().cloned()),
            None => by_config.push((config.as_str(), layers.as_slice(), tags.clone())),
        }
    }
    for (config, layers, tags) in &by_config {
        for d in std::iter::once(*config).chain(layers.iter().map(|l| l.digest.as_str())) {
            if !written.iter().any(|w| w == d) {
                written.push(d.to_owned());
            }
        }
        manifest.push(SavedImage {
            config: blob(config),
            repo_tags: (!tags.is_empty()).then(|| tags.iter().map(|t| tagged(t)).collect()),
            layers: layers.iter().map(|l| blob(&l.digest)).collect(),
        });
    }
    // As containerd's exporter writes the layout: its directories, then
    // every member in name order.
    if !written.is_empty() {
        append_dir(&mut tar, "blobs/")?;
        append_dir(&mut tar, "blobs/sha256/")?;
    }
    written.sort();
    for d in &written {
        append_file(&mut tar, &blob(d), &store.blob_path(d)?)?;
    }
    let layout = !index.is_empty();
    if layout {
        let index = Layout { schema_version: 2, media_type: OCI_INDEX, manifests: index };
        append_bytes(&mut tar, "index.json", &serde_json::to_vec(&index).map_err(io::Error::other)?, 0o644)?;
    }
    append_bytes(&mut tar, "manifest.json", &serde_json::to_vec(&manifest).map_err(io::Error::other)?, 0o644)?;
    if layout {
        append_bytes(&mut tar, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#, 0o444)?;
    }
    tar.into_inner()?.flush()
}

/// One image of `manifest.json`, its fields in Docker's order.
#[derive(serde::Serialize)]
struct SavedImage {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "RepoTags")]
    repo_tags: Option<Vec<String>>,
    #[serde(rename = "Layers")]
    layers: Vec<String>,
}

/// One image's place in a saved archive: the descriptor `index.json` names,
/// the blobs to write, the roots whose referrers go with it, and the record
/// `manifest.json` is written from.
struct Exported {
    descriptor: Option<Descriptor>,
    blobs: Vec<String>,
    roots: Vec<String>,
    legacy: Option<(String, Vec<Layer>, Vec<String>)>,
}

/// What `image` holds in an archive of `platforms`.
fn export_of(store: &Store, image: &Image, platforms: &SavePlatforms<'_>) -> io::Result<Exported> {
    let tags = if image.is_dangling() { Vec::new() } else { vec![image.name.clone()] };
    let own = || Some((image.config_digest.clone(), image.layers.clone(), tags.clone()));
    let Some(root) = image.root.as_deref() else {
        // A record with no root here (a commit, an import) is the manifest a
        // push of it sends: only manifest.json carries it, whatever platform
        // was asked for.
        let blobs: Vec<String> = std::iter::once(image.config_digest.clone()).chain(image.layers.iter().map(|l| l.digest.clone())).filter(|d| store.blob_path(d).is_ok_and(|p| p.is_file())).collect();
        return Ok(Exported { descriptor: None, blobs, roots: Vec::new(), legacy: own() });
    };
    let SavePlatforms::Only { want, single } = platforms else {
        return Ok(Exported { descriptor: Some(index_entry(store, image, root)?), blobs: store.root_blobs(root).into_iter().collect(), roots: vec![root.to_owned()], legacy: own() });
    };
    // The manifests of a root whose platform was asked for, in the order its
    // index lists them, as containerd's exporter walks an image's target.
    let chosen: Vec<ManifestSummary> = store
        .manifest_summaries(image)
        .into_iter()
        .filter(|m| m.available && matches!(&m.kind, ManifestKind::Image { platform, .. } if want(platform)))
        .collect();
    if chosen.is_empty() {
        // A platform the image does not have here: the archive names the root
        // and carries no more of it, as containerd's exporter skips content
        // it does not have.
        return Ok(Exported { descriptor: Some(index_entry(store, image, root)?), blobs: vec![root.to_owned()], roots: vec![root.to_owned()], legacy: own() });
    }
    // manifest.json names the first platform exported, as containerd's
    // manifestsRecord writes the one its exporter chose.
    let legacy = store.manifest_image(image.name.clone(), root, &chosen[0].digest)?.map(|r| (r.config_digest, r.layers, tags));
    let (descriptor, blobs, roots) = if *single {
        let first = &chosen[0];
        (Some(narrowed_entry(store, image, &first.descriptor, &first.digest)?), store.root_blobs(&first.digest).into_iter().collect(), vec![first.digest.clone()])
    } else {
        let mut blobs = vec![root.to_owned()];
        let mut roots = vec![root.to_owned()];
        for m in &chosen {
            blobs.extend(store.root_blobs(&m.digest));
            roots.push(m.digest.clone());
        }
        (Some(index_entry(store, image, root)?), blobs, roots)
    };
    Ok(Exported { descriptor, blobs, roots, legacy })
}

/// index.json's entry for one manifest of an image, as containerd's exporter
/// lists a requested platform: the descriptor its index lists, with the
/// image's name appended.
fn narrowed_entry(store: &Store, image: &Image, listed: &Value, digest: &str) -> io::Result<Descriptor> {
    let mut annotations: std::collections::BTreeMap<String, String> = listed["annotations"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect();
    if let Some(r) = Reference::parse(&image.name).ok().filter(|r| !r.is_digest() && !image.is_dangling()) {
        annotations.insert("io.containerd.image.name".into(), format!("{}/{}:{}", r.registry, r.repository, r.reference));
        annotations.insert("org.opencontainers.image.ref.name".into(), r.reference.clone());
    }
    annotations.extend(store.source_labels(digest)?);
    let content = store.read_manifest(digest)?;
    let media_type = listed["mediaType"].as_str().map(str::to_owned).unwrap_or_else(|| crate::store::media_type(&content, None));
    let size = match listed["size"].as_u64() {
        Some(size) => size,
        None => std::fs::metadata(store.blob_path(digest)?)?.len(),
    };
    Ok(Descriptor { media_type, digest: digest.to_owned(), size, annotations, platform: listed["platform"].is_object().then(|| listed["platform"].clone()), artifact_type: None })
}

/// `index.json`, its fields in the order of the OCI types Docker writes.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Layout {
    schema_version: u32,
    media_type: &'static str,
    manifests: Vec<Descriptor>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    annotations: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact_type: Option<String>,
}

/// index.json's entry for `image`'s root, annotated as containerd writes
/// an image's target: the annotations it was stored under, then the full
/// reference and its tag.
fn index_entry(store: &Store, image: &Image, root: &str) -> io::Result<Descriptor> {
    let content = store.read_manifest(root)?;
    let media_type = crate::store::media_type(&content, None);
    let size = std::fs::metadata(store.blob_path(root)?)?.len();
    let mut annotations = store.root_annotations(root)?;
    if let Some(r) = Reference::parse(&image.name).ok().filter(|r| !r.is_digest() && !image.is_dangling()) {
        annotations.insert("io.containerd.image.name".into(), format!("{}/{}:{}", r.registry, r.repository, r.reference));
        annotations.insert("org.opencontainers.image.ref.name".into(), r.reference.clone());
    }
    annotations.extend(store.source_labels(root)?);
    Ok(Descriptor { media_type, digest: root.to_owned(), size, annotations, platform: None, artifact_type: None })
}

/// index.json's entry for a referrer kept with `subject`, as containerd's
/// exporter lists one its image does not reach otherwise: the media type
/// and artifact type its manifest names, and its subject.
fn referrer_entry(store: &Store, subject: &str, referrer: &str) -> io::Result<Descriptor> {
    let m = store.read_manifest(referrer)?;
    Ok(Descriptor {
        media_type: m["mediaType"].as_str().unwrap_or_default().to_owned(),
        digest: referrer.to_owned(),
        size: std::fs::metadata(store.blob_path(referrer)?)?.len(),
        annotations: std::collections::BTreeMap::from([(SUBJECT.to_owned(), subject.to_owned())]),
        platform: None,
        artifact_type: m["artifactType"].as_str().filter(|t| !t.is_empty()).map(str::to_owned),
    })
}

/// A blob, read-only as containerd's content store keeps it.
fn append_file<W: Write>(tar: &mut tar::Builder<W>, name: &str, path: &std::path::Path) -> io::Result<()> {
    let mut f = std::fs::File::open(path)?;
    let mut h = header(f.metadata()?.len(), 0o444, tar::EntryType::Regular)?;
    tar.append_data(&mut h, name, &mut f)
}

fn append_bytes<W: Write>(tar: &mut tar::Builder<W>, name: &str, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut h = header(bytes.len() as u64, mode, tar::EntryType::Regular)?;
    tar.append_data(&mut h, name, bytes)
}

fn append_dir<W: Write>(tar: &mut tar::Builder<W>, name: &str) -> io::Result<()> {
    let mut h = header(0, 0o755, tar::EntryType::Directory)?;
    tar.append_data(&mut h, name, io::empty())
}

/// A USTAR header as Go's archive/tar writes one for Docker: owner and
/// device fields as octal zeros, time zero.
fn header(size: u64, mode: u32, kind: tar::EntryType) -> io::Result<tar::Header> {
    let mut h = tar::Header::new_ustar();
    h.set_size(size);
    h.set_mode(mode);
    h.set_mtime(0);
    h.set_uid(0);
    h.set_gid(0);
    h.set_device_major(0)?;
    h.set_device_minor(0)?;
    h.set_entry_type(kind);
    Ok(h)
}

/// `alpine` → `alpine:latest`, as RepoTags spell it.
fn tagged(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    if last.contains(':') || name.contains('@') { name.to_owned() } else { format!("{name}:latest") }
}

/// What kind of tar a layer file is, from its first bytes.
fn media_type_of(path: &std::path::Path) -> io::Result<&'static str> {
    let mut magic = [0u8; 4];
    let n = std::fs::File::open(path)?.read(&mut magic)?;
    Ok(match &magic[..n] {
        [0x1f, 0x8b, ..] => "application/vnd.oci.image.layer.v1.tar+gzip",
        [0x28, 0xb5, 0x2f, 0xfd] => "application/vnd.oci.image.layer.v1.tar+zstd",
        _ => "application/vnd.oci.image.layer.v1.tar",
    })
}

/// Which way Docker's containerd store makes an image's manifest from its
/// config and layers, each serialized as moby serializes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MadeManifest {
    /// `docker commit`, moby's `writeContentsForImage`: indented, its
    /// media type first.
    Commit,
    /// `docker import`, moby's `ImportImage`: compact, its schema version
    /// first.
    Import,
}

/// Stores the OCI manifest Docker's containerd store makes for a commit or
/// an import from `image`'s config and layers, and makes it the image's
/// root and manifest, as Docker's image targets it: the image saves as an
/// OCI layout naming it, and its repository digest is it.
pub fn put_made_manifest(lease: &Lease, image: &mut Image, made: MadeManifest) -> io::Result<()> {
    let config_size = std::fs::metadata(lease.store().blob_path(&image.config_digest)?)?.len();
    let bytes = made_manifest(made, &image.config_digest, config_size, &image.layers)?;
    let mut blob = lease.ingest()?;
    blob.write_all(&bytes)?;
    let (digest, _) = blob.finish()?;
    image.digest = digest.clone();
    image.root = Some(digest);
    Ok(())
}

fn made_manifest(made: MadeManifest, config_digest: &str, config_size: u64, layers: &[Layer]) -> io::Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Content<'a> {
        media_type: &'a str,
        digest: &'a str,
        size: u64,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Committed<'a> {
        media_type: &'static str,
        schema_version: u32,
        config: Content<'a>,
        layers: Vec<Content<'a>>,
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Imported<'a> {
        schema_version: u32,
        media_type: &'static str,
        config: Content<'a>,
        layers: Vec<Content<'a>>,
    }
    let config = Content { media_type: OCI_CONFIG, digest: config_digest, size: config_size };
    let layers = layers.iter().map(|l| Content { media_type: &l.media_type, digest: &l.digest, size: l.size }).collect();
    let mut out = Vec::new();
    match made {
        MadeManifest::Commit => {
            let mut json = serde_json::Serializer::with_formatter(&mut out, serde_json::ser::PrettyFormatter::with_indent(b"    "));
            serde::Serialize::serialize(&Committed { media_type: OCI_MANIFEST, schema_version: 2, config, layers }, &mut json).map_err(io::Error::other)?;
        }
        MadeManifest::Import => serde_json::to_writer(&mut out, &Imported { schema_version: 2, media_type: OCI_MANIFEST, config, layers }).map_err(io::Error::other)?,
    }
    Ok(out)
}

/// Fails for an image config that is no object, or whose `config` or
/// `rootfs` is none, as Docker does when it decodes one.
pub fn check_config(config: &Value) -> io::Result<()> {
    let parts = [("", Some(config)), (".config", config.get("config").filter(|c| !c.is_null())), (".rootfs", config.get("rootfs").filter(|r| !r.is_null()))];
    match parts.iter().find(|(_, part)| part.is_some_and(|part| !part.is_object())) {
        Some((name, _)) => Err(invalid(format!("the image config{name} is not a JSON object"))),
        None => Ok(()),
    }
}

/// An image record from its config JSON. Platform metadata is validated:
/// absent `os`/`architecture` are the documented legacy fallback (os
/// `linux`, the host's architecture); present values must be nonempty
/// strings and aliases normalize. Bad metadata fails, it does not pass.
pub fn from_config(name: String, config_digest: &str, config: &Value, layers: Vec<Layer>) -> io::Result<Image> {
    check_config(config)?;
    let c = &config["config"];
    let strings = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let os = match &config["os"] {
        Value::Null => "linux".to_owned(),
        Value::String(s) if !s.trim().is_empty() => s.trim().to_lowercase(),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "image config has a non-string or empty os")),
    };
    let arch = match &config["architecture"] {
        Value::Null => crate::registry::Platform::host_linux().architecture,
        Value::String(s) => crate::registry::normalize_arch(s).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("image config architecture {s:?} is not a platform architecture")))?,
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "image config architecture must be a string")),
    };
    Ok(Image {
        name,
        // Loaded images have no registry manifest; the config names them.
        digest: config_digest.to_owned(),
        index_digest: None,
        config_digest: config_digest.to_owned(),
        size: layers.iter().map(|l| l.size).sum(),
        layers,
        platform: format!("{os}/{arch}"),
        created: text(&config["created"]),
        pulled_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        config: RunConfig {
            env: strings(&c["Env"]),
            entrypoint: strings(&c["Entrypoint"]),
            cmd: strings(&c["Cmd"]),
            working_dir: text(&c["WorkingDir"]),
            user: text(&c["User"]),
        },
        root: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch() -> std::path::PathBuf {
        // Tests run in parallel: each gets its own directory.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("ctrs-archive-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn an_imported_layer_must_read_as_a_whole_tar() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(5);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, "etc/hello", &b"hello"[..]).unwrap();
        let whole = tar.into_inner().unwrap();
        let mut copy = Vec::new();
        let digest = read_tar(&whole[..], &mut copy).unwrap();
        assert_eq!((digest, copy), (crate::store::sha256_digest(&whole), whole.clone()), "the diff ID, and every byte it read");
        let refused = |bad: &[u8]| {
            let mut copy = Vec::new();
            match read_tar(bad, &mut copy) {
                Err(IngestError::NotATar { digest, why }) => (digest, why.kind(), why.to_string(), copy.len()),
                other => panic!("{other:?}"),
            }
        };
        for bad in [&b"not a tar archive\n"[..], &whole[..600]] {
            assert_eq!(refused(bad), (crate::store::sha256_digest(bad), io::ErrorKind::UnexpectedEof, "unexpected EOF".to_owned(), bad.len()), "named by the digest of all it was sent");
        }
        assert_eq!(refused(&[7u8; 1024]), (crate::store::sha256_digest(&[7u8; 1024]), io::ErrorKind::InvalidData, "invalid tar header".to_owned(), 1024));
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let config = json!({"os": "linux", "architecture": "arm64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["echo", "hi"], "Env": ["A=1"]}});
        let (cfg, _) = put(&serde_json::to_vec(&config).unwrap());
        let (layer, size) = put(b"\x1f\x8bnot really gzip");
        let image = from_config("demo:1".into(), &cfg, &config, vec![Layer { digest: layer.clone(), size, media_type: media_type_of(&store.blob_path(&layer).unwrap()).unwrap().into() }]).unwrap();
        store.put_image(image.clone()).unwrap();

        let mut tarball = Vec::new();
        save(&store, std::slice::from_ref(&image), &mut tarball).unwrap();
        let mut members = Vec::new();
        for e in tar::Archive::new(tarball.as_slice()).entries().unwrap() {
            let e = e.unwrap();
            let h = e.header();
            assert_eq!(&h.as_bytes()[108..124], b"0000000\x000000000\x00", "owners as octal zeros, as Go writes them");
            members.push((String::from_utf8_lossy(&e.path_bytes()).into_owned(), h.entry_type(), h.mode().unwrap()));
        }
        let blob = |d: &str| format!("blobs/sha256/{}", d.strip_prefix("sha256:").unwrap());
        let mut blobs = [(blob(&cfg), tar::EntryType::Regular, 0o444), (blob(&layer), tar::EntryType::Regular, 0o444)];
        blobs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut want = vec![("blobs/".to_owned(), tar::EntryType::Directory, 0o755), ("blobs/sha256/".to_owned(), tar::EntryType::Directory, 0o755)];
        want.extend(blobs);
        want.push(("manifest.json".into(), tar::EntryType::Regular, 0o644));
        assert_eq!(members, want);
        let manifest = tar::Archive::new(tarball.as_slice()).entries().unwrap().map(Result::unwrap).find(|e| e.path_bytes().as_ref() == b"manifest.json").map(|mut e| {
            let mut s = String::new();
            e.read_to_string(&mut s).unwrap();
            s
        });
        assert_eq!(manifest.unwrap(), format!(r#"[{{"Config":"{}","RepoTags":["demo:1"],"Layers":["{}"]}}]"#, blob(&cfg), blob(&layer)));

        let other = Store::open(dir.join("other")).unwrap();
        let loaded = load(&other, tarball.as_slice()).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "demo:1");
        assert_eq!(loaded[0].config.cmd, ["echo", "hi"]);
        assert_eq!(loaded[0].layers[0].digest, layer);
        assert!(loaded[0].layers[0].media_type.ends_with("gzip"));
        assert_eq!(other.find("demo:1").unwrap().unwrap().config_digest, cfg);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The manifests Docker Engine 29.5.2's containerd store made for a
    /// commit and an import, byte for byte from the same config and layers.
    #[test]
    fn made_manifests_are_dockers_byte_for_byte() {
        let gzipped = |digest: &str, size| Layer { digest: digest.into(), size, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() };
        let committed = made_manifest(
            MadeManifest::Commit,
            "sha256:fa859e864d7cde76071a712e6726cd46623726366d3ba4a9857fd918b183125d",
            788,
            &[gzipped("sha256:0aeae9e5c96856ad8a51ac2a81bf4ce73766c2199992b92fd9302dd7ec7a38de", 4190221), gzipped("sha256:a0b8de9ed5f8fbd798f878631cda0b24acf89bdfadcd3df3293d2b58df3dbb87", 99)],
        )
        .unwrap();
        assert_eq!((crate::store::sha256_digest(&committed).as_str(), committed.len()), ("sha256:cd651d5102f7ae01e96f089463cae8e934ca8fcda826af166de7eef7d01c5487", 743));
        let imported = made_manifest(
            MadeManifest::Import,
            "sha256:da153ea1283da50ec9565e7516df8721bcb4776e0c69f13a7d4d815d5e0f879a",
            296,
            &[gzipped("sha256:66c6d3188def326cbe5a367e8ee01f4221dab5a7d96b814f11f1893992442830", 352)],
        )
        .unwrap();
        assert_eq!((crate::store::sha256_digest(&imported).as_str(), imported.len()), ("sha256:ad6e62255ea286058824a05b2272f4df580788f4404f19736dc0022ce992c994", 401));
    }

    /// A commit or an import is its manifest's image: it saves as an OCI
    /// layout naming that manifest, and loads back with it as its root.
    #[test]
    fn a_made_manifest_saves_as_the_root_and_loads_back() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let config = json!({"os": "linux", "architecture": "arm64", "rootfs": {"type": "layers", "diff_ids": []}});
        let (cfg, _) = put(&serde_json::to_vec(&config).unwrap());
        let (layer, size) = put(b"\x1f\x8bnot really gzip");
        let mut image = from_config("demo:1".into(), &cfg, &config, vec![Layer { digest: layer, size, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() }]).unwrap();
        put_made_manifest(&fixture, &mut image, MadeManifest::Import).unwrap();
        let manifest = image.root.clone().unwrap();
        assert_eq!(image.digest, manifest);
        assert_eq!(store.read_manifest(&manifest).unwrap()["config"]["digest"], json!(cfg));
        store.put_image(image.clone()).unwrap();
        drop(fixture);

        let mut tarball = Vec::new();
        save(&store, std::slice::from_ref(&image), &mut tarball).unwrap();
        let index = saved_index(&tarball);
        assert_eq!(index["manifests"], json!([{"mediaType": OCI_MANIFEST, "digest": manifest, "size": store.blob_path(&manifest).unwrap().metadata().unwrap().len(), "annotations": {"io.containerd.image.name": "docker.io/library/demo:1", "org.opencontainers.image.ref.name": "1"}}]));
        let other = Store::open(dir.join("other")).unwrap();
        let loaded = load(&other, tarball.as_slice()).unwrap();
        assert_eq!((loaded[0].root.as_deref(), loaded[0].digest.as_str(), loaded[0].config_digest.as_str()), (Some(manifest.as_str()), manifest.as_str(), cfg.as_str()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A referrer kept with a manifest of a saved root is listed after the
    /// roots with its subject, as containerd's exporter lists one, and its
    /// blobs are written; a load keeps it with that subject again and makes
    /// no image of it.
    #[test]
    fn kept_referrers_save_after_the_roots_and_load_back() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let config = json!({"os": "linux", "architecture": "arm64", "rootfs": {"type": "layers", "diff_ids": []}});
        let (cfg, cfg_size) = put(&serde_json::to_vec(&config).unwrap());
        let (layer, size) = put(b"\x1f\x8bnot really gzip");
        let manifest = json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": {"mediaType": OCI_CONFIG, "digest": cfg, "size": cfg_size}, "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer, "size": size}]});
        let (root, _) = put(&serde_json::to_vec(&manifest).unwrap());
        let (empty, _) = put(b"{}");
        let (bundle, bundle_size) = put(b"{\"bundle\":true}");
        let artifact = "application/vnd.dev.sigstore.bundle.v0.3+json";
        let referrer = json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "artifactType": artifact, "config": {"mediaType": "application/vnd.oci.empty.v1+json", "digest": empty, "size": 2}, "layers": [{"mediaType": artifact, "digest": bundle, "size": bundle_size}]});
        let (signed, signed_size) = put(&serde_json::to_vec(&referrer).unwrap());
        store.add_referrers(&root, [signed.clone()].into()).unwrap();
        let image = store.root_image("demo:1".into(), &root).unwrap();
        store.put_image(image.clone()).unwrap();
        drop(fixture);
        assert!(store.blob_path(&bundle).unwrap().is_file(), "the image keeps its referrer's blobs");

        let listed = json!({"mediaType": OCI_MANIFEST, "digest": signed, "size": signed_size, "annotations": {"io.containerd.manifest.subject": root}, "artifactType": artifact});
        let mut tarball = Vec::new();
        save(&store, std::slice::from_ref(&image), &mut tarball).unwrap();
        assert_eq!(saved_index(&tarball)["manifests"].as_array().unwrap()[1..], *std::slice::from_ref(&listed));
        let names: Vec<String> = tar::Archive::new(tarball.as_slice()).entries().unwrap().map(|e| e.unwrap().path().unwrap().display().to_string()).collect();
        assert!([&signed, &empty, &bundle].iter().all(|d| names.contains(&format!("blobs/sha256/{}", &d[7..]))), "{names:?}");

        let other = Store::open(dir.join("other")).unwrap();
        let loaded = load(&other, tarball.as_slice()).unwrap();
        assert_eq!(loaded.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["demo:1"]);
        assert_eq!(other.images().unwrap().len(), 1, "no image of the referrer");
        let mut again = Vec::new();
        save(&other, &loaded, &mut again).unwrap();
        assert_eq!(saved_index(&again)["manifests"].as_array().unwrap()[1..], [listed]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An archive whose config declares nothing loads with the documented
    /// fallback (os linux, the host's architecture) — that is a load
    /// fallback, not registry validation.
    #[test]
    fn absent_platform_metadata_falls_back_and_aliases_normalize() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let config = json!({"created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}});
        let bytes = archive_of(&store, &config, None);
        let loaded = load(&store, bytes.as_slice()).unwrap();
        let host = crate::registry::Platform::host_linux();
        assert_eq!(loaded[0].platform, format!("linux/{}", host.architecture));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn architecture_aliases_normalize_on_load() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let config = json!({"os": "linux", "architecture": "x86_64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}});
        let bytes = archive_of(&store, &config, None);
        let loaded = load(&store, bytes.as_slice()).unwrap();
        assert_eq!(loaded[0].platform, "linux/amd64");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A foreign-OS image loads as a foreign record; it cannot run, and it
    /// is not silently relabeled as linux.
    #[test]
    fn a_foreign_os_config_loads_as_foreign() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let config = json!({"os": "windows", "architecture": "amd64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["cmd", "/c"]}});
        let bytes = archive_of(&store, &config, None);
        let loaded = load(&store, bytes.as_slice()).unwrap();
        assert_eq!(loaded[0].platform, "windows/amd64");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_or_nonstring_platform_metadata_fails() {
        for cfg in [
            json!({"os": "", "architecture": "amd64", "config": {}}),
            json!({"os": "linux", "architecture": "", "config": {}}),
            json!({"os": 7, "architecture": "amd64", "config": {}}),
            json!({"os": "linux", "architecture": 7, "config": {}}),
        ] {
            let dir = scratch();
            let store = Store::open(&dir).unwrap();
            let bytes = archive_of(&store, &cfg, None);
            assert!(load(&store, bytes.as_slice()).is_err(), "{cfg}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Builds a docker-save-layout archive carrying `config` and one
    /// trivial layer; `tag` names the image (or none for an untagged id).
    fn archive_of(store: &Store, config: &Value, tag: Option<&str>) -> Vec<u8> {
        archive_with(store, config, tag, b"layer-bytes")
    }

    fn archive_with(store: &Store, config: &Value, tag: Option<&str>, layer: &[u8]) -> Vec<u8> {
        let fixture = store.lease();
        let config_bytes = serde_json::to_vec(config).unwrap();
        let (config_digest, _) = {
            let mut w = fixture.ingest().unwrap();
            std::io::Write::write_all(&mut w, &config_bytes).unwrap();
            w.finish().unwrap()
        };
        let (layer_digest, _) = {
            let mut w = fixture.ingest().unwrap();
            std::io::Write::write_all(&mut w, layer).unwrap();
            w.finish().unwrap()
        };
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, data: &[u8]| {
            let mut h = tar::Header::new_ustar();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, name, data).unwrap();
        };
        let manifest = json!([{
            "Config": format!("{config_digest}.json").replace("sha256:", ""),
            "RepoTags": tag.map_or_else(Vec::new, |t| vec![t.to_owned()]),
            "Layers": [layer_digest],
        }]);
        add(&format!("{config_digest}.json").replace("sha256:", ""), &config_bytes);
        add(&layer_digest, layer);
        add("manifest.json", &serde_json::to_vec(&manifest).unwrap());
        b.into_inner().unwrap()
    }

    #[test]
    fn rejects_archives_without_a_manifest() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_size(1);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, "x", &b"x"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        assert!(load(&store, bytes.as_slice()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn digest_of(bytes: &[u8]) -> String {
        use sha2::Digest;
        format!("sha256:{}", sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>())
    }

    /// An archive that had lost a layer, or whose layer had changed on a disk
    /// or on its way, loaded as a good image and ran with what it had.
    #[test]
    fn a_classic_archive_whose_layers_are_not_its_configs_does_not_load() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let load_with = |diff_ids: &[&str]| {
            let config = json!({"os": "linux", "architecture": "arm64", "config": {}, "rootfs": {"type": "layers", "diff_ids": diff_ids}});
            let made = scratch();
            let bytes = archive_of(&Store::open(&made).unwrap(), &config, Some("layers:1"));
            std::fs::remove_dir_all(&made).unwrap();
            load(&store, bytes.as_slice()).map(|images| images.len()).map_err(|e| e.to_string())
        };
        let (real, other) = (digest_of(b"layer-bytes"), digest_of(b"layer-bytez"));
        assert_eq!(load_with(&[&other]), Err(format!("invalid diffID for layer 0: expected {other:?}, got {real:?}")));
        assert_eq!(load_with(&[&real, &other]), Err("invalid manifest, layers length mismatch: expected 1, got 2".into()));
        assert!(store.images().unwrap().is_empty());
        assert_eq!(load_with(&[&real]), Ok(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Such an image loaded, and a commit of a container made from it ended
    /// the engine.
    #[test]
    fn an_image_config_that_is_no_object_does_not_load() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        for (config, part) in [(json!([[]]), ""), (json!({"config": "x"}), ".config"), (json!({"config": null, "rootfs": []}), ".rootfs")] {
            let made = scratch();
            let bytes = archive_of(&Store::open(&made).unwrap(), &config, Some("odd:1"));
            std::fs::remove_dir_all(&made).unwrap();
            let e = load(&store, bytes.as_slice()).unwrap_err();
            assert_eq!(e.to_string(), format!("the image config{part} is not a JSON object"));
        }
        assert!(store.images().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// And a compressed layer's config names its tar: one with other content,
    /// or cut short, loaded and ran.
    #[test]
    fn a_classic_archives_compressed_layers_are_its_configs_too() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let (tar, other) = (b"layer-bytes", b"layer-bytez");
        let gzip = |data: &[u8]| {
            let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut w, data).unwrap();
            w.finish().unwrap()
        };
        let zstd = |data: &[u8]| ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest);
        let load_layer = |layer: &[u8]| {
            let config = json!({"os": "linux", "architecture": "arm64", "config": {}, "rootfs": {"type": "layers", "diff_ids": [digest_of(tar)]}});
            let made = scratch();
            let bytes = archive_with(&Store::open(&made).unwrap(), &config, Some("layers:1"), layer);
            std::fs::remove_dir_all(&made).unwrap();
            load(&store, bytes.as_slice()).map(|images| images[0].layers[0].digest.clone()).map_err(|e| e.to_string())
        };
        for compress in [&gzip as &dyn Fn(&[u8]) -> Vec<u8>, &zstd] {
            assert_eq!(load_layer(&compress(other)), Err(format!("invalid diffID for layer 0: expected {:?}, got {:?}", digest_of(tar), digest_of(other))));
            let whole = compress(tar);
            assert!(load_layer(&whole[..whole.len() - 3]).unwrap_err().starts_with("layer 0: "));
            assert!(store.images().unwrap().is_empty());
            assert_eq!(load_layer(&whole), Ok(digest_of(&whole)));
            store.remove_image("layers:1").unwrap();
        }
        // A layer may be compressed in parts.
        assert!(load_layer(&[zstd(&tar[..5]), zstd(&tar[5..])].concat()).is_ok());
        assert!(load_layer(&[gzip(&tar[..5]), gzip(&tar[5..])].concat()).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The classic docker-archive layout (podman save, older docker save):
    /// the config is a top-level `<hex>.json`, layers are `<hex>.tar`, with
    /// a `repositories` file and, in the legacy layout, per-layer json.
    #[test]
    fn loads_classic_archives_with_a_top_level_config_json() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let add = |b: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8]| {
            let mut h = tar::Header::new_ustar();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, name, data).unwrap();
        };
        let mut layer = tar::Builder::new(Vec::new());
        add(&mut layer, "etc/hello.txt", b"hello ctrs\n");
        let layer = layer.into_inner().unwrap();
        let config = json!({"architecture": "arm64", "os": "linux", "created": "2026-11-09T00:00:00Z",
            "config": {"Env": ["PATH=/usr/bin"], "Cmd": ["/bin/true"]},
            "rootfs": {"type": "layers", "diff_ids": [digest_of(&layer)]}});
        let config = serde_json::to_vec(&config).unwrap();
        let manifest = json!([{"Config": "91df036f.json", "RepoTags": ["minirepro:flat"], "Layers": ["5e1a.tar"]}]);

        let mut b = tar::Builder::new(Vec::new());
        add(&mut b, "91df036f.json", &config); // before manifest.json, as tar sorts it
        add(&mut b, "5e1a.tar", &layer);
        add(&mut b, "5e1a/json", b"{\"id\":\"5e1a\"}");
        add(&mut b, "index.json", b"{\"schemaVersion\":2}");
        add(&mut b, "manifest.json", &serde_json::to_vec(&manifest).unwrap());
        add(&mut b, "repositories", b"{\"minirepro\":{\"flat\":\"5e1a\"}}");
        let bytes = b.into_inner().unwrap();

        let images = load(&store, bytes.as_slice()).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, "minirepro:flat");
        assert_eq!(store.read_config(&images[0].config_digest).unwrap(), config);
        assert_eq!(images[0].layers.len(), 1);
        // Only the config and the layer stay in the store.
        let blobs = std::fs::read_dir(store.blob_path(&images[0].config_digest).unwrap().parent().unwrap()).unwrap().count();
        assert_eq!(blobs, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A load that fails after ingesting blobs removes what no image record
    /// uses: a crafted archive cannot park its bytes in the store by
    /// failing late.
    #[test]
    fn a_failed_load_does_not_park_blobs_in_the_store() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_size(4);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, "layer", &b"data"[..]).unwrap();
        let bytes = b.into_inner().unwrap(); // no manifest.json
        assert!(load(&store, bytes.as_slice()).is_err());
        let blobs = std::fs::read_dir(dir.join("blobs/sha256")).map(|d| d.count()).unwrap_or(0);
        assert_eq!(blobs, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_load_that_is_no_image_archive_fails_in_dockers_words() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_size(2);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, "x", &b"hi"[..]).unwrap();
        let no_manifest = b.into_inner().unwrap();
        let cut = &no_manifest[..700];
        for (input, error) in [(&b"nope"[..], "unexpected EOF"), (cut, "unexpected EOF"), (&b""[..], "unrecognized image format"), (no_manifest.as_slice(), "unrecognized image format")] {
            assert_eq!(load(&store, input).map_err(|e| e.to_string()).err().as_deref(), Some(error), "{} bytes", input.len());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An image whose record was written before a later entry fails keeps
    /// its blobs: the index is the source of truth for pruning.
    #[test]
    fn a_failed_load_keeps_blobs_for_images_it_recorded() {
        // Built by a producer store so the consumer's `before` is empty and
        // the blobs count as freshly ingested.
        let producer = scratch();
        let bytes = {
            let store = Store::open(&producer).unwrap();
            let fixture = store.lease();
            let put = |bytes: &[u8]| {
                let mut w = fixture.ingest().unwrap();
                std::io::Write::write_all(&mut w, bytes).unwrap();
                w.finish().unwrap()
            };
            let config = json!({"os": "linux", "architecture": "arm64", "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["echo"]}});
            let config_bytes = serde_json::to_vec(&config).unwrap();
            let (config_digest, _) = put(&config_bytes);
            let (layer_digest, _) = put(b"layer-bytes");
            let hex = |d: &str| d.strip_prefix("sha256:").unwrap_or(d).to_owned();
            let mut b = tar::Builder::new(Vec::new());
            let mut add = |name: &str, data: &[u8]| {
                let mut h = tar::Header::new_ustar();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_entry_type(tar::EntryType::Regular);
                b.append_data(&mut h, name, data).unwrap();
            };
            add(&format!("{}.json", hex(&config_digest)), &config_bytes);
            add(&layer_digest, b"layer-bytes");
            // The second entry references a config the archive does not
            // carry, so the load fails after the first image is recorded.
            let manifest = json!([
                {"Config": format!("{}.json", hex(&config_digest)), "RepoTags": ["keep:1"], "Layers": [layer_digest]},
                {"Config": "0000000000000000000000000000000000000000000000000000000000000000.json", "RepoTags": ["drop:1"], "Layers": []},
            ]);
            add("manifest.json", &serde_json::to_vec(&manifest).unwrap());
            b.into_inner().unwrap()
        };
        std::fs::remove_dir_all(&producer).unwrap();
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        assert!(load(&store, bytes.as_slice()).is_err());
        assert!(store.find("keep:1").unwrap().is_some());
        let blobs = std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count();
        assert_eq!(blobs, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An OCI image layout as BuildKit's oci exporter and `docker save` on
    /// Docker's containerd store write it: blobs, then index.json naming
    /// the root, optionally manifest.json for the host platform.
    struct Layout {
        files: Vec<(String, Vec<u8>)>,
    }

    impl Layout {
        fn new() -> Self {
            Layout { files: Vec::new() }
        }

        fn blob(&mut self, bytes: &[u8]) -> Value {
            let digest = crate::store::sha256_digest(bytes);
            self.files.push((format!("blobs/sha256/{}", &digest[7..]), bytes.to_vec()));
            json!({"digest": digest, "size": bytes.len()})
        }

        fn json_blob(&mut self, media_type: &str, v: &Value) -> Value {
            let mut d = self.blob(&serde_json::to_vec(v).unwrap());
            d["mediaType"] = json!(media_type);
            d
        }

        /// One platform's image: its config labels it, its layer is a tar.
        fn image(&mut self, arch: &str) -> Value {
            let config = self.json_blob("application/vnd.oci.image.config.v1+json", &json!({"os": "linux", "architecture": arch, "config": {"Cmd": ["/bin/true"], "Labels": {"arch": arch}}}));
            let mut layer = self.blob(format!("layer-{arch}").as_bytes());
            layer["mediaType"] = json!("application/vnd.oci.image.layer.v1.tar+gzip");
            let mut m = self.json_blob(OCI_MANIFEST, &json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": config, "layers": [layer]}));
            m["platform"] = json!({"os": "linux", "architecture": arch});
            m
        }

        fn attestation(&mut self, of: &Value, predicate: &str) -> Value {
            let config = self.json_blob("application/vnd.oci.image.config.v1+json", &json!({}));
            let mut statement = self.blob(b"{}");
            statement["mediaType"] = json!("application/vnd.in-toto+json");
            statement["annotations"] = json!({"in-toto.io/predicate-type": predicate});
            let mut m = self.json_blob(OCI_MANIFEST, &json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": config, "layers": [statement]}));
            m["platform"] = json!({"os": "unknown", "architecture": "unknown"});
            m["annotations"] = json!({"vnd.docker.reference.type": "attestation-manifest", "vnd.docker.reference.digest": of["digest"]});
            m
        }

        fn index(&mut self, manifests: Vec<Value>) -> Value {
            self.json_blob(OCI_INDEX, &json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": manifests}))
        }

        /// The archive: `root` named in index.json, plus `manifest_json`.
        fn tar(mut self, mut root: Value, name: Option<&str>, manifest_json: Option<Value>) -> Vec<u8> {
            if let Some(n) = name {
                root["annotations"] = json!({"io.containerd.image.name": n, "org.opencontainers.image.ref.name": "latest"});
            }
            self.files.push(("oci-layout".into(), br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec()));
            self.files.push(("index.json".into(), serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [root]})).unwrap()));
            if let Some(m) = manifest_json {
                self.files.push(("manifest.json".into(), serde_json::to_vec(&m).unwrap()));
            }
            let mut b = tar::Builder::new(Vec::new());
            for (name, data) in &self.files {
                let mut h = tar::Header::new_ustar();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_entry_type(tar::EntryType::Regular);
                b.append_data(&mut h, name, data.as_slice()).unwrap();
            }
            b.into_inner().unwrap()
        }
    }

    const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
    const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
    const PROVENANCE: &str = "https://slsa.dev/provenance/v0.2";

    /// docker save on the reference: the host platform in manifest.json.
    fn docker_save_entry(image: &Value, layout: &Layout) -> Value {
        let manifest = layout.files.iter().find(|(n, _)| n.ends_with(&image["digest"].as_str().unwrap()[7..])).map(|(_, b)| serde_json::from_slice::<Value>(b).unwrap()).unwrap();
        let path = |d: &Value| format!("blobs/sha256/{}", &d["digest"].as_str().unwrap()[7..]);
        json!([{"Config": path(&manifest["config"]), "RepoTags": ["app:latest"], "Layers": manifest["layers"].as_array().unwrap().iter().map(path).collect::<Vec<_>>()}])
    }

    fn blob_count(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir.join("blobs/sha256")).map(|d| d.count()).unwrap_or(0)
    }

    fn unique_blobs(l: &Layout) -> usize {
        l.files.iter().map(|(n, _)| n).collect::<std::collections::BTreeSet<_>>().len()
    }

    fn saved_index(tarball: &[u8]) -> Value {
        let mut t = tar::Archive::new(tarball);
        let mut e = t.entries().unwrap().map(Result::unwrap).find(|e| e.path().unwrap().to_str() == Some("index.json")).expect("index.json");
        let mut b = Vec::new();
        e.read_to_end(&mut b).unwrap();
        serde_json::from_slice(&b).unwrap()
    }

    #[test]
    fn a_multi_platform_index_loads_whole_and_saves_as_it_came() {
        let host = crate::registry::Platform::host_linux().architecture;
        let other = if host == "arm64" { "amd64" } else { "arm64" };
        for with_manifest_json in [false, true] {
            let dir = scratch();
            let store = Store::open(&dir).unwrap();
            let mut l = Layout::new();
            let (mine, theirs) = (l.image(&host), l.image(other));
            let entry = docker_save_entry(&mine, &l);
            let sbom = l.attestation(&mine, "https://spdx.dev/Document");
            let index = l.index(vec![theirs.clone(), mine.clone(), sbom]);
            let root = index["digest"].as_str().unwrap().to_owned();
            let blobs = unique_blobs(&l);
            load(&store, l.tar(index, Some("docker.io/library/app:latest"), with_manifest_json.then_some(entry)).as_slice()).unwrap();
            let app = store.find("app:latest").unwrap().unwrap();
            assert_eq!(app.platform, format!("linux/{host}"));
            assert_eq!((app.digest.as_str(), app.index_digest.as_deref(), app.root.as_deref()), (mine["digest"].as_str().unwrap(), Some(root.as_str()), Some(root.as_str())));
            assert_eq!(app.repo_digest(), Some(format!("app@{root}")));
            assert_eq!(blob_count(&dir), blobs, "every platform and attestation stays");
            let wanted = crate::registry::Platform { os: "linux".into(), architecture: other.into() };
            let theirs_record = store.platform_image(&app, &wanted).unwrap().expect("the other platform");
            assert_eq!((theirs_record.digest.as_str(), theirs_record.platform.as_str()), (theirs["digest"].as_str().unwrap(), format!("linux/{other}").as_str()));

            let mut tarball = Vec::new();
            save(&store, std::slice::from_ref(&app), &mut tarball).unwrap();
            let saved = saved_index(&tarball);
            assert_eq!(saved["manifests"][0]["digest"], json!(root));
            assert_eq!(saved["manifests"][0]["annotations"]["io.containerd.image.name"], json!("docker.io/library/app:latest"));
            let again = Store::open(dir.join("again")).unwrap();
            load(&again, tarball.as_slice()).unwrap();
            let reloaded = again.find("app:latest").unwrap().unwrap();
            assert_eq!((reloaded.digest, reloaded.index_digest, reloaded.root), (app.digest.clone(), app.index_digest.clone(), app.root.clone()));
            assert_eq!(blob_count(&dir.join("again")), blobs, "saved whole");

            store.remove_image("app:latest").unwrap();
            assert_eq!(blob_count(&dir), 0, "removing the image frees all its root holds");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// The platforms a save holds: `docker save --platform` writes the
    /// manifest it was asked for as the root, with its config and layers
    /// alone, and every platform asked for with the image's index.
    #[test]
    fn a_saved_platform_holds_that_platform_alone() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let amd = l.image("amd64");
        let arm = l.image("arm64");
        let index = l.index(vec![amd.clone(), arm.clone()]);
        let root = index["digest"].as_str().unwrap().to_owned();
        load(&store, l.tar(index, Some("docker.io/library/multi:latest"), None).as_slice()).unwrap();
        let image = store.find("multi:latest").unwrap().unwrap();
        let arm64 = |p: &Value| p["architecture"] == json!("arm64");
        let names = |tarball: &[u8]| -> Vec<String> { tar::Archive::new(tarball).entries().unwrap().map(|e| e.unwrap().path().unwrap().display().to_string()).collect() };
        let path_of = |d: &Value| format!("blobs/sha256/{}", &d["digest"].as_str().unwrap()[7..]);
        let (arm_manifest, amd_manifest) = (path_of(&arm), path_of(&amd));
        let arm_manifest_digest = arm["digest"].as_str().unwrap().to_owned();

        let mut one = Vec::new();
        save_selected(&store, std::slice::from_ref(&image), SavePlatforms::Only { want: &arm64, single: true }, &mut one).unwrap();
        let saved = saved_index(&one);
        assert_eq!(saved["manifests"].as_array().unwrap().len(), 1);
        assert_eq!(saved["manifests"][0]["digest"], json!(arm_manifest_digest), "the platform's manifest is the root");
        assert_eq!(saved["manifests"][0]["platform"], json!({"os": "linux", "architecture": "arm64"}));
        assert_eq!(saved["manifests"][0]["annotations"]["io.containerd.image.name"], json!("docker.io/library/multi:latest"));
        let held = names(&one);
        assert!(held.contains(&arm_manifest), "{held:?}");
        assert!(!held.contains(&amd_manifest) && !held.iter().any(|n| n.ends_with(&root[7..])), "the other platform and the index stay out: {held:?}");
        assert_eq!(held.iter().filter(|n| n.starts_with("blobs/sha256/") && n.len() > "blobs/sha256/".len()).count(), 3, "that manifest, its config and its layer");

        let mut both = Vec::new();
        let any = |_: &Value| true;
        save_selected(&store, std::slice::from_ref(&image), SavePlatforms::Only { want: &any, single: false }, &mut both).unwrap();
        assert_eq!(saved_index(&both)["manifests"][0]["digest"], json!(root), "several platforms keep the image's index");
        let held = names(&both);
        assert!(held.contains(&arm_manifest) && held.contains(&amd_manifest), "{held:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `docker load --platform` records that platform alone: its manifest is
    /// the image's root and nothing else the archive held stays.
    #[test]
    fn a_load_of_a_platform_keeps_that_platform_alone() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let amd = l.image("amd64");
        let arm = l.image("arm64");
        let index = l.index(vec![amd.clone(), arm.clone()]);
        let root = index["digest"].as_str().unwrap().to_owned();
        let archive = l.tar(index, Some("docker.io/library/one:latest"), None);
        let arm64 = |p: &Value| p["architecture"] == json!("arm64");
        let loaded = load_selected(&store, archive.as_slice(), Some(&arm64)).unwrap();
        assert_eq!(loaded.len(), 1);
        let image = store.find("one:latest").unwrap().unwrap();
        assert_eq!((image.platform.as_str(), image.digest.as_str(), image.root.as_deref()), ("linux/arm64", arm["digest"].as_str().unwrap(), Some(arm["digest"].as_str().unwrap())));
        assert!(!store.blob_path(&root).unwrap().is_file(), "the archive's index went with the platform not kept");
        assert!(!store.blob_path(amd["digest"].as_str().unwrap()).unwrap().is_file(), "the other platform's manifest too");
        assert_eq!(blob_count(&dir), 3, "that platform's manifest, its config and its layer");

        // An archive that provides none of the platforms records nothing.
        let windows = |p: &Value| p["os"] == json!("windows");
        let mut again = Layout::new();
        let amd = again.image("amd64");
        let archive = again.tar(amd, Some("docker.io/library/one:latest"), None);
        assert!(load_selected(&store, archive.as_slice(), Some(&windows)).unwrap().is_empty());
        assert!(store.find("one:latest").unwrap().is_some(), "the image already here stays");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save writes a root's descriptor as it was stored, as Docker's
    /// containerd store writes an image's target: a load's annotations
    /// stay, and a root stored with none, as a pull stores one, has no
    /// config.digest for its manifest.
    #[test]
    fn a_root_saves_the_annotations_it_was_stored_under() {
        let saved_annotations = |store: &Store, name: &str| {
            let image = store.find(name).unwrap().unwrap();
            let mut tarball = Vec::new();
            save(store, std::slice::from_ref(&image), &mut tarball).unwrap();
            saved_index(&tarball)["manifests"][0]["annotations"].clone()
        };
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let plain = l.image("arm64");
        load(&store, l.tar(plain, Some("docker.io/library/plain:latest"), None).as_slice()).unwrap();
        assert_eq!(saved_annotations(&store, "plain:latest"), json!({"io.containerd.image.name": "docker.io/library/plain:latest", "org.opencontainers.image.ref.name": "latest"}));

        let mut l = Layout::new();
        let mut built = l.image("amd64");
        let config = serde_json::from_slice::<Value>(&l.files.iter().find(|(n, _)| n.ends_with(&built["digest"].as_str().unwrap()[7..])).unwrap().1).unwrap()["config"]["digest"].clone();
        built["annotations"] = json!({"config.digest": config, "com.example.kept": "1", "io.containerd.image.name": "docker.io/library/built:latest", "org.opencontainers.image.ref.name": "latest"});
        load(&store, l.tar(built, None, None).as_slice()).unwrap();
        assert_eq!(saved_annotations(&store, "built:latest"), json!({"com.example.kept": "1", "config.digest": config, "io.containerd.image.name": "docker.io/library/built:latest", "org.opencontainers.image.ref.name": "latest"}));

        store.remove_image("built:latest").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("annotations.json")).unwrap(), "{}", "a freed root's annotations go with it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_oci_layout_without_manifest_json_loads_its_platform() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let arm = l.image("arm64");
        let provenance = l.attestation(&arm, PROVENANCE);
        let index = l.index(vec![arm.clone(), provenance]);
        let root = index["digest"].as_str().unwrap().to_owned();
        let blobs = unique_blobs(&l);
        let loaded = load(&store, l.tar(index, Some("docker.io/library/app:latest"), None).as_slice()).unwrap();
        assert_eq!(blob_count(&dir), blobs, "the provenance stays with the image");
        assert_eq!(loaded.len(), 1);
        let app = store.find("app:latest").unwrap().unwrap();
        assert_eq!((app.platform.as_str(), app.digest.as_str(), app.index_digest.as_deref()), ("linux/arm64", arm["digest"].as_str().unwrap(), Some(root.as_str())));
        assert_eq!(app.layers[0].media_type, "application/vnd.oci.image.layer.v1.tar+gzip");
        assert_eq!(app.root.as_deref(), Some(root.as_str()));
        std::fs::remove_dir_all(&dir).unwrap();

        // A bare manifest root with no name loads untagged.
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let amd = l.image("amd64");
        let loaded = load(&store, l.tar(amd, None, None).as_slice()).unwrap();
        assert_eq!(loaded[0].name, loaded[0].config_digest);
        assert_eq!(loaded[0].platform, "linux/amd64");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_docker_save_with_provenance_loads_with_its_digests() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let arm = l.image("arm64");
        let entry = docker_save_entry(&arm, &l);
        let provenance = l.attestation(&arm, PROVENANCE);
        let index = l.index(vec![arm.clone(), provenance]);
        let root = index["digest"].as_str().unwrap().to_owned();
        load(&store, l.tar(index, Some("docker.io/library/app:latest"), Some(entry)).as_slice()).unwrap();
        let app = store.find("app:latest").unwrap().unwrap();
        assert_eq!(app.digest, arm["digest"].as_str().unwrap());
        assert_eq!(app.repo_digest(), Some(format!("app@{root}")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A two-platform docker save taken on the other architecture: its
    /// manifest.json names that platform, its index.json the image's index.
    /// The name keeps the index root, as containerd's import reads index.json.
    #[test]
    fn a_save_from_the_other_architecture_loads_with_its_index_root() {
        let host = crate::registry::Platform::host_linux().architecture;
        let other = if host == "arm64" { "amd64" } else { "arm64" };
        for pick in [None, Some(host.as_str()), Some(other)] {
            let picked = |p: &Value| pick.is_some_and(|arch| p["architecture"] == json!(arch));
            let want: Option<&dyn Fn(&Value) -> bool> = pick.map(|_| &picked as _);
            let platform = pick.unwrap_or(&host);
            let dir = scratch();
            let store = Store::open(&dir).unwrap();
            let mut l = Layout::new();
            let (mine, theirs) = (l.image(&host), l.image(other));
            let entry = docker_save_entry(&theirs, &l);
            let index = l.index(vec![theirs.clone(), mine.clone()]);
            let root = index["digest"].as_str().unwrap().to_owned();
            let loaded = load_selected(&store, l.tar(index, Some("docker.io/library/app:latest"), Some(entry)).as_slice(), want).unwrap();
            assert_eq!(loaded.len(), 1, "{platform}");
            let app = store.find("app:latest").unwrap().expect("the name is loaded");
            let chosen = if platform == host { &mine } else { &theirs };
            assert_eq!(app.platform, format!("linux/{platform}"));
            assert_eq!(app.digest, chosen["digest"].as_str().unwrap());
            if want.is_none() {
                assert_eq!((app.index_digest.as_deref(), app.root.as_deref()), (Some(root.as_str()), Some(root.as_str())));
                assert_eq!(app.repo_digest(), Some(format!("app@{root}")));
            } else {
                assert_eq!(app.root.as_deref(), chosen["digest"].as_str());
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A commit with a sparse file of some GiB made an image that the agent
    /// refused at each start, as its layer shrank to a thousandth.
    #[test]
    fn a_layer_is_never_smaller_than_what_the_agent_lets_expand() {
        for (expanded, compressed) in [(3 << 30, 3_132_091), (64 << 30, 1), ((1 << 30) + 1, 1 << 20)] {
            assert!(expanded > ctrs_proto::expansion_cap(compressed));
            let mut added = Counted { inner: io::sink(), bytes: 0 };
            fill_up(expanded, compressed, &mut added).unwrap();
            assert!(expanded <= ctrs_proto::expansion_cap(compressed + added.bytes), "{expanded}");
            assert!(compressed + added.bytes <= expanded / 256 + (1 << 20), "and by no more than that takes: {}", added.bytes);
        }
        let mut none = Vec::new();
        fill_up(1 << 30, 1, &mut none).unwrap();
        assert!(none.is_empty(), "most layers are left as they are");

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(b"the layer").unwrap();
        let mut blob = gz.finish().unwrap();
        fill_up(2 << 30, blob.len() as u64, &mut blob).unwrap();
        let mut read = Vec::new();
        flate2::read::MultiGzDecoder::new(&blob[..]).read_to_end(&mut read).unwrap();
        assert_eq!(read, b"the layer");
        assert!(blob.len() > 8 << 20);
    }

    #[test]
    fn capped_reader_fails_past_the_limit() {
        let data = b"abcd";
        let mut over = Capped { inner: &data[..], left: 3 };
        let mut buf = [0u8; 4];
        let err = over.read_exact(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut exact = Capped { inner: &data[..], left: 4 };
        exact.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"abcd");
    }

    #[test]
    fn tags_get_latest() {
        assert_eq!(tagged("alpine"), "alpine:latest");
        assert_eq!(tagged("localhost:5000/app"), "localhost:5000/app:latest");
        assert_eq!(tagged("app:1"), "app:1");
    }
}
