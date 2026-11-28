//! `docker load` and `docker save`: image tarballs in Docker's format
//! (`manifest.json` naming a config and layer files per image), which is
//! also what `docker buildx build --load` produces, and OCI image layouts
//! (`index.json` naming the root), which BuildKit's oci exporter and
//! Docker's containerd store write. Archives are streamed: each file goes
//! straight into the blob store as it is read.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::reference::Reference;
use crate::store::{Image, Layer, RunConfig, Store};

/// Largest JSON file kept in memory while reading an archive.
const MAX_JSON: u64 = 4 << 20;
/// Largest single blob kept while reading an archive; the guest caps
/// expansion, the host store must cap ingest or a crafted archive fills the
/// disk (the blob digest only covers bytes already written).
const MAX_BLOB: u64 = 64 << 30;
/// Largest whole archive kept while reading: a crafted tar of many sub-cap
/// blobs would otherwise fill the disk. Fails closed past the budget.
const MAX_TOTAL: u64 = 64 << 30;
/// How BuildKit marks an index entry that attests another.
const ATTESTATION: &str = "attestation-manifest";
const PROVENANCE: &str = "https://slsa.dev/provenance/";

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

/// Reads an archive into the store. Returns the images it named.
///
/// Any failure undoes what this load ingested (blobs no image recorded
/// references), so a crafted archive cannot park up to MAX_TOTAL bytes in
/// the store by failing late. Blobs an image record already points at are
/// kept.
pub fn load(store: &Store, archive: impl Read) -> io::Result<Vec<Image>> {
    let before: Vec<Image> = store.images()?;
    let existed = |d: &str| before.iter().any(|i| i.config_digest == d || i.layers.iter().any(|l| l.digest == d));
    let mut ingested: Vec<String> = Vec::new();
    let mut total: u64 = 0;
    let mut loaded: Vec<Image> = Vec::new();
    let result = load_inner(store, archive, &existed, &mut ingested, &mut total, &mut loaded);
    // Files no recorded image uses do not stay. On a failure, blobs no
    // recorded image points at are removed instead: the index is the source
    // of truth, so an image whose put_image wrote images.json but failed
    // later keeps its blobs. If the index cannot be read, nothing is
    // removed.
    // An unreadable index prunes nothing: orphaned blobs are harmless; a blob
    // an image still needs is not.
    if let Ok(images) = store.images() {
        let used = |d: &str| images.iter().any(|i| i.config_digest == d || i.layers.iter().any(|l| l.digest == d));
        for d in ingested.iter().filter(|d| !used(d)) {
            if let Ok(path) = store.blob_path(d) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    result.map(|()| loaded)
}

/// The load itself: read every regular file into the store, then verify the
/// manifest and record its images. The caller prunes `ingested` afterwards,
/// on both the success and the failure path.
fn load_inner(store: &Store, archive: impl Read, existed: &dyn Fn(&str) -> bool, ingested: &mut Vec<String>, total: &mut u64, loaded: &mut Vec<Image>) -> io::Result<()> {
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
        // `<hex>.json`. Files no image names are removed after the manifest.
        if *total >= MAX_TOTAL {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "archive exceeds the total size limit"));
        }
        let mut w = store.ingest()?;
        io::copy(&mut Capped { inner: &mut entry, left: MAX_BLOB.min(MAX_TOTAL - *total) }, &mut w)?;
        let (digest, size) = w.finish()?;
        *total += size;
        if !existed(&digest) {
            ingested.push(digest.clone());
        }
        files.insert(path, (digest, size));
    }
    // Docker's containerd store names every platform and attestation in
    // index.json and only the host platform in manifest.json.
    let roots = match &oci_index {
        Some(bytes) => oci_roots(store, bytes)?,
        None => Vec::new(),
    };
    let Some(manifest) = manifest else {
        if roots.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not an image archive: no manifest.json or index.json"));
        }
        for root in &roots {
            let image = load_root(store, root)?;
            store.put_image(image.clone())?;
            loaded.push(image);
        }
        return Ok(());
    };
    let entries: Vec<Value> = serde_json::from_slice(&manifest).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("manifest.json: {e}")))?;
    let lookup = |p: &str| files.get(p.trim_start_matches("./")).cloned().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("archive is missing {p}")));
    for m in &entries {
        let (config_digest, _) = lookup(m["Config"].as_str().unwrap_or_default())?;
        let config: Value = serde_json::from_slice(&store.read_config(&config_digest)?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("image config: {e}")))?;
        let mut layers = Vec::new();
        for l in m["Layers"].as_array().into_iter().flatten() {
            let (digest, size) = lookup(l.as_str().unwrap_or_default())?;
            let media_type = media_type_of(&store.blob_path(&digest)?)?;
            layers.push(Layer { digest, size, media_type: media_type.to_owned() });
        }
        let names: Vec<String> = m["RepoTags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|t| Reference::parse(t).map(|r| r.short()).unwrap_or_else(|_| t.to_owned()))
            .collect();
        // An untagged image is known by its id.
        let names = if names.is_empty() { vec![config_digest.clone()] } else { names };
        let root = roots.iter().find(|r| r.config == config_digest);
        for name in names {
            let mut image = from_config(name, &config_digest, &config, layers.clone())?;
            if let Some(r) = root {
                image.digest = r.manifest.clone();
                image.index_digest = r.index.clone();
            }
            store.put_image(image.clone())?;
            loaded.push(image);
        }
    }
    Ok(())
}

/// One image an OCI layout's index.json names: its platform manifest, the
/// index that manifest was picked from, and the name the root carries.
struct OciRoot {
    manifest: String,
    index: Option<String>,
    name: Option<String>,
    config: String,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// A manifest or index the archive carried, already in the store.
fn read_json(store: &Store, digest: &str) -> io::Result<Value> {
    let path = store.blob_path(digest)?;
    if !path.is_file() {
        return Err(invalid(format!("archive is missing {digest}")));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(MAX_JSON).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| invalid(format!("{digest}: {e}")))
}

fn platform_of(d: &Value) -> String {
    let p = &d["platform"];
    let mut s = format!("{}/{}", p["os"].as_str().unwrap_or("?"), p["architecture"].as_str().unwrap_or("?"));
    if let Some(v) = p["variant"].as_str() {
        s = format!("{s}/{v}");
    }
    s
}

/// The images index.json names, refusing what the store cannot keep: it
/// holds one platform per image and no attestations, so an index of
/// several platforms, or attesting anything but provenance, is refused
/// rather than cut down. Provenance is dropped: Docker's containerd store
/// saves buildx's default provenance with every image it built.
fn oci_roots(store: &Store, index_json: &[u8]) -> io::Result<Vec<OciRoot>> {
    let index: Value = serde_json::from_slice(index_json).map_err(|e| invalid(format!("index.json: {e}")))?;
    let mut roots = Vec::new();
    for root in index["manifests"].as_array().into_iter().flatten() {
        let digest = root["digest"].as_str().ok_or_else(|| invalid("index.json: a manifest without a digest"))?;
        let name = root["annotations"]["io.containerd.image.name"].as_str().and_then(|n| Reference::parse(n).ok()).map(|r| r.short());
        let content = read_json(store, digest)?;
        let Some(entries) = content["manifests"].as_array() else {
            let config = content["config"]["digest"].as_str().unwrap_or_default().to_owned();
            roots.push(OciRoot { manifest: digest.to_owned(), index: None, name, config });
            continue;
        };
        let (attestations, images): (Vec<&Value>, Vec<&Value>) = entries.iter().partition(|m| m["annotations"]["vnd.docker.reference.type"].as_str() == Some(ATTESTATION));
        if images.len() > 1 {
            let mut platforms: Vec<String> = images.iter().map(|m| platform_of(m)).collect();
            platforms.sort();
            return Err(invalid(format!(
                "ctrs keeps one platform per image, so it cannot load this archive's {} image without losing platforms: load one platform (docker save --platform, buildx build --platform)",
                platforms.join(", ")
            )));
        }
        let image = images.first().ok_or_else(|| invalid(format!("index {digest} names no image")))?;
        if image["manifests"].is_array() || image["mediaType"].as_str().is_some_and(|t| t.contains("index") || t.contains("manifest.list")) {
            return Err(invalid(format!("index {digest} nests another index, which ctrs does not load")));
        }
        for a in attestations {
            let manifest = read_json(store, a["digest"].as_str().unwrap_or_default())?;
            for layer in manifest["layers"].as_array().into_iter().flatten() {
                let predicate = layer["annotations"]["in-toto.io/predicate-type"].as_str().unwrap_or("an unknown");
                if !predicate.starts_with(PROVENANCE) {
                    return Err(invalid(format!(
                        "ctrs's image store keeps no attestations, so it cannot load this archive's {predicate} attestation: save or export the image without it (buildx build --sbom=false)"
                    )));
                }
            }
        }
        let manifest = image["digest"].as_str().ok_or_else(|| invalid(format!("index {digest}: an entry without a digest")))?;
        let config = read_json(store, manifest)?["config"]["digest"].as_str().unwrap_or_default().to_owned();
        roots.push(OciRoot { manifest: manifest.to_owned(), index: Some(digest.to_owned()), name, config });
    }
    Ok(roots)
}

/// The image record for an OCI layout root with no manifest.json entry.
fn load_root(store: &Store, root: &OciRoot) -> io::Result<Image> {
    let m = read_json(store, &root.manifest)?;
    let config_digest = Some(root.config.as_str()).filter(|c| !c.is_empty()).ok_or_else(|| invalid(format!("manifest {} has no config", root.manifest)))?;
    let config: Value = serde_json::from_slice(&store.read_config(config_digest)?).map_err(|e| invalid(format!("image config: {e}")))?;
    let mut layers = Vec::new();
    for l in m["layers"].as_array().into_iter().flatten() {
        let (Some(digest), Some(size)) = (l["digest"].as_str(), l["size"].as_u64()) else {
            return Err(invalid(format!("manifest {}: a layer without digest and size", root.manifest)));
        };
        if !store.has_blob(digest, size) {
            return Err(invalid(format!("archive is missing layer {digest}")));
        }
        layers.push(Layer { digest: digest.to_owned(), size, media_type: l["mediaType"].as_str().unwrap_or_default().to_owned() });
    }
    let name = root.name.clone().unwrap_or_else(|| config_digest.to_owned());
    let mut image = from_config(name, config_digest, &config, layers)?;
    image.digest = root.manifest.clone();
    image.index_digest = root.index.clone();
    Ok(image)
}

/// Writes `images` as one archive `docker load` reads back.
pub fn save(store: &Store, images: &[Image], out: impl Write) -> io::Result<()> {
    let mut tar = tar::Builder::new(out);
    let mut written: Vec<String> = Vec::new();
    let mut manifest = Vec::new();
    // Images that share a config are one entry with several tags.
    let mut by_config: Vec<(&Image, Vec<String>)> = Vec::new();
    for i in images {
        match by_config.iter_mut().find(|(first, _)| first.config_digest == i.config_digest) {
            Some((_, tags)) => tags.push(i.name.clone()),
            None => by_config.push((i, if i.name.starts_with("sha256:") { vec![] } else { vec![i.name.clone()] })),
        }
    }
    for (image, tags) in &by_config {
        let blob = |d: &str| format!("blobs/sha256/{}", d.strip_prefix("sha256:").unwrap_or(d));
        for d in std::iter::once(&image.config_digest).chain(image.layers.iter().map(|l| &l.digest)) {
            if written.contains(d) {
                continue;
            }
            let path = store.blob_path(d)?;
            let mut f = std::fs::File::open(&path)?;
            let mut h = tar::Header::new_ustar();
            h.set_size(f.metadata()?.len());
            h.set_mode(0o644);
            h.set_mtime(0);
            h.set_entry_type(tar::EntryType::Regular);
            tar.append_data(&mut h, blob(d), &mut f)?;
            written.push(d.clone());
        }
        manifest.push(json!({
            "Config": blob(&image.config_digest),
            "RepoTags": tags.iter().map(|t| tagged(t)).collect::<Vec<_>>(),
            "Layers": image.layers.iter().map(|l| blob(&l.digest)).collect::<Vec<_>>(),
        }));
    }
    let bytes = serde_json::to_vec(&manifest).map_err(io::Error::other)?;
    let mut h = tar::Header::new_ustar();
    h.set_size(bytes.len() as u64);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut h, "manifest.json", bytes.as_slice())?;
    tar.into_inner()?.flush()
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

/// An image record from its config JSON. Platform metadata is validated:
/// absent `os`/`architecture` are the documented legacy fallback (os
/// `linux`, the host's architecture); present values must be nonempty
/// strings and aliases normalize. Bad metadata fails, it does not pass.
pub fn from_config(name: String, config_digest: &str, config: &Value, layers: Vec<Layer>) -> io::Result<Image> {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        // Tests run in parallel: each gets its own directory.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("ctrs-archive-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let put = |bytes: &[u8]| {
            let mut w = store.ingest().unwrap();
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
        let config_bytes = serde_json::to_vec(config).unwrap();
        let (config_digest, _) = {
            let mut w = store.ingest().unwrap();
            std::io::Write::write_all(&mut w, &config_bytes).unwrap();
            w.finish().unwrap()
        };
        let layer = b"layer-bytes".to_vec();
        let (layer_digest, _) = {
            let mut w = store.ingest().unwrap();
            std::io::Write::write_all(&mut w, &layer).unwrap();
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
        add(&layer_digest, &layer);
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
            "rootfs": {"type": "layers", "diff_ids": ["sha256:00"]}});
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

    /// An image whose record was written before a later entry fails keeps
    /// its blobs: the index is the source of truth for pruning.
    #[test]
    fn a_failed_load_keeps_blobs_for_images_it_recorded() {
        // Built by a producer store so the consumer's `before` is empty and
        // the blobs count as freshly ingested.
        let producer = scratch();
        let bytes = {
            let store = Store::open(&producer).unwrap();
            let put = |bytes: &[u8]| {
                let mut w = store.ingest().unwrap();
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

    #[test]
    fn a_multi_platform_index_is_refused_not_cut_to_one_platform() {
        for with_manifest_json in [false, true] {
            let dir = scratch();
            let store = Store::open(&dir).unwrap();
            let mut l = Layout::new();
            let (arm, amd) = (l.image("arm64"), l.image("amd64"));
            let entry = docker_save_entry(&arm, &l);
            let index = l.index(vec![arm, amd]);
            let bytes = l.tar(index, Some("docker.io/library/app:latest"), with_manifest_json.then_some(entry));
            let err = load(&store, bytes.as_slice()).unwrap_err().to_string();
            assert!(err.contains("one platform per image") && err.contains("linux/amd64, linux/arm64"), "{err}");
            assert!(store.images().unwrap().is_empty());
            assert_eq!(blob_count(&dir), 0, "a refused load parks nothing");
            std::fs::remove_dir_all(&dir).unwrap();
        }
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
        let loaded = load(&store, l.tar(index, Some("docker.io/library/app:latest"), None).as_slice()).unwrap();
        assert_eq!(loaded.len(), 1);
        let app = store.find("app:latest").unwrap().unwrap();
        assert_eq!((app.platform.as_str(), app.digest.as_str(), app.index_digest.as_deref()), ("linux/arm64", arm["digest"].as_str().unwrap(), Some(root.as_str())));
        assert_eq!(app.layers[0].media_type, "application/vnd.oci.image.layer.v1.tar+gzip");
        assert_eq!(blob_count(&dir), 2, "the config and the layer stay; the provenance goes");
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

    #[test]
    fn attestations_other_than_provenance_are_refused() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let mut l = Layout::new();
        let arm = l.image("arm64");
        let entry = docker_save_entry(&arm, &l);
        let sbom = l.attestation(&arm, "https://spdx.dev/Document");
        let index = l.index(vec![arm, sbom]);
        let err = load(&store, l.tar(index, Some("app"), Some(entry)).as_slice()).unwrap_err().to_string();
        assert!(err.contains("https://spdx.dev/Document attestation"), "{err}");
        assert!(store.images().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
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
