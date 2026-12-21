//! The managed builder: one BuildKit (moby/buildkit) in a privileged
//! container the daemon makes itself on first need, its cache in a named
//! volume. It starts when a build wants it and stops after a few idle
//! minutes, so between builds it costs nothing.
//!
//! It is the same container buildx's docker-container builder `ctrs-build`
//! uses (`buildx_buildkit_ctrs-build0`, cache volume `…_state`), so caches
//! from before carry over and there is one builder, not two: with buildx,
//! `docker build` reaches it through `buildctl dial-stdio` (builds.rs sets
//! that builder up); without buildx, the docker CLI, Compose and SDKs send
//! the classic `POST /build`, which [`build`] runs here with `buildctl`.
//! Either way BuildKit keeps the build in its history, which the window's
//! Builds view reads (through buildx, so only where buildx is installed).

use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use ctrs_image::store::Previous;
use ctrs_image::{Client, Reference};
use ctrs_proto::Stream;

use super::api::{self, Next};
use super::engine::{Engine, Error, ExecConfig, Status};
use super::output::Reader;
use super::http::{self, Request};

/// The image buildx's docker-container driver runs, by the tag it uses. A
/// ctrs-owned builder never depends on it: provisioning resolves the
/// immutable pin, not this mutable tag.
pub const IMAGE: &str = "moby/buildkit:buildx-stable-1";
/// The frozen managed identity (2026-11-14): the index of
/// `moby/buildkit:v0.35.0`, its per-platform manifests and configs, and the
/// version they report. Index to index, manifest to manifest, config to
/// container image ID — a tag or version string never proves identity.
const PINNED: &str = "moby/buildkit@sha256:aa632b921ef07411d2cb77292cd34213d4f7b384001d6fceef1e1f25bf9752bb";
const PINNED_VERSION: &str = "v0.35.0";
const PINNED_EMULATOR: &str = "QEMU 10.2.3";

struct ManagedIdentity {
    os_arch: &'static str,
    index: &'static str,
    manifest: &'static str,
    config: &'static str,
}

const IDENTITY_AMD64: ManagedIdentity = ManagedIdentity {
    os_arch: "linux/amd64",
    index: "sha256:aa632b921ef07411d2cb77292cd34213d4f7b384001d6fceef1e1f25bf9752bb",
    manifest: "sha256:a521fc1fd903a46c611c733dd692548512232fba2e0386d6055846a903d05a71",
    config: "sha256:04715b97f7210e7d3fa070701cc44fbd15b2bfceeecf060b2bbba8237c60a9fb",
};
const IDENTITY_ARM64: ManagedIdentity = ManagedIdentity {
    os_arch: "linux/arm64",
    index: "sha256:aa632b921ef07411d2cb77292cd34213d4f7b384001d6fceef1e1f25bf9752bb",
    manifest: "sha256:7dc61a9fab7c7f5a50b1cdbbefa4180829e68c6c0172206eb54ad934de097ddf",
    config: "sha256:8429389a5051c2dd8247d6d78f82e8960e03e7e9935561d202c6f9cf05a0e016",
};

/// The managed identity selected for this host, by the same rule the pull
/// uses to pick a platform out of the index.
fn managed() -> &'static ManagedIdentity {
    match ctrs_image::Platform::host_linux().architecture.as_str() {
        "arm64" | "aarch64" => &IDENTITY_ARM64,
        _ => &IDENTITY_AMD64,
    }
}

/// What BuildKit version a container runs, by its verified image ID (the
/// config digest of the image it was created from); `unknown` for custom
/// images. This is a cryptographic observation, not a probe.
fn buildkit_version_of(image_id: &str) -> &'static str {
    if image_id == IDENTITY_AMD64.config || image_id == IDENTITY_ARM64.config {
        PINNED_VERSION
    } else {
        "unknown"
    }
}

/// The bundled emulator version for an image ID, as above; custom images
/// report `unknown`.
fn emulator_version_of(image_id: &str) -> &'static str {
    if image_id == IDENTITY_AMD64.config || image_id == IDENTITY_ARM64.config {
        PINNED_EMULATOR
    } else {
        "unknown"
    }
}
/// Marks the container as ctrs's builder. It stays in `docker ps`, as
/// buildx's does on any engine.
const LABEL: &str = "dev.ctrs.builder";
/// The cgroup the pinned BuildKit image moves buildkitd into at start
/// (`BUILDKIT_SETUP_CGROUPV2_ROOT=1`); its build steps run in others.
const BUILDKITD_CGROUP: &str = "init";

pub fn host_loopback_cgroup(labels: &Value) -> Option<&'static str> {
    labels.get(LABEL).is_some_and(|v| v == "1").then_some(BUILDKITD_CGROUP)
}
/// Per build: the context and registry logins, in the builder's own /tmp.
const WORK: &str = "/tmp/ctrs-build";
/// Largest bare Dockerfile (a body that isn't an archive) read into memory.
const MAX_DOCKERFILE: u64 = 8 << 20;
const GB: u64 = 1 << 30;

/// Builds running now; the idle watch never stops the builder under one.
static BUILDS: AtomicUsize = AtomicUsize::new(0);
/// When the builder was last seen busy (Unix seconds; 0 = not seen running).
static LAST_USE: AtomicU64 = AtomicU64::new(0);
/// Builds with a `buildid`: (build id, builder container, work dir).
static CANCELLABLE: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());
/// Making, starting and stopping the builder, one at a time. Never held
/// across a pull of its image, which [`PULL`] keeps to one at a time.
static ENSURE: Mutex<Option<Incarnation>> = Mutex::new(None);
static PAUSE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Pulling the BuildKit image. Apart from [`ENSURE`]: on a slow network
/// the pull takes minutes, and buildx looking for its container (which it
/// gives 20 s) or the idle watch must not wait for it.
static PULL: Mutex<()> = Mutex::new(());
/// `buildx_buildkit_ctrs-build0`: buildx's name for the BuildKit container
/// of builder `ctrs-build`'s first node.
pub fn container_name() -> String {
    format!("buildx_buildkit_{}0", crate::builds::BUILDER)
}

fn volume_name() -> String {
    format!("{}_state", container_name())
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The builder container as one record, or none. Owned means carrying
/// ctrs's builder label at create time.
#[derive(Debug, Clone)]
pub struct BuilderSnapshot {
    pub id: String,
    pub name: String,
    pub status: Status,
    pub paused: bool,
    /// The image reference the container was created from.
    pub image: String,
    /// The image ID the container was created from: the config digest.
    pub image_id: String,
    pub owned: bool,
    /// buildkitd runs with [`BUILDKITD_FLAGS`]; an older container also
    /// listened on TCP at its bridge address.
    pub current_flags: bool,
    pub created: SystemTime,
}

fn snapshot(c: &super::engine::Container) -> BuilderSnapshot {
    BuilderSnapshot {
        id: c.id.clone(),
        name: c.name.clone(),
        status: c.status,
        paused: c.paused,
        image: c.spec.image.clone(),
        image_id: c.spec.image_id.clone(),
        owned: c.spec.labels.as_object().is_some_and(|l| l.get(LABEL).is_some_and(|v| v == "1")),
        current_flags: c.spec.cmd == BUILDKITD_FLAGS,
        created: c.created,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Incarnation {
    id: String,
    pid: u32,
    started: SystemTime,
    pause_epoch: u64,
}

fn incarnation(c: &super::engine::Container) -> Option<Incarnation> {
    fingerprint(&c.id, c.pid, c.started, c.status, c.paused, c.vm_stopped, PAUSE_EPOCH.load(Ordering::Relaxed))
}

fn fingerprint(id: &str, pid: u32, started: Option<SystemTime>, status: Status, paused: bool, vm_stopped: bool, pause_epoch: u64) -> Option<Incarnation> {
    if id.is_empty() || pid == 0 || status != Status::Running || paused || vm_stopped {
        return None;
    }
    let started = started?.duration_since(UNIX_EPOCH).ok().filter(|d| !d.is_zero())?;
    Some(Incarnation { id: id.to_owned(), pid, started: UNIX_EPOCH + started, pause_epoch })
}

pub(super) fn invalidate_readiness() {
    PAUSE_EPOCH.fetch_add(1, Ordering::Relaxed);
}

fn current_incarnation(engine: &Engine, id: &str) -> Option<Incarnation> {
    engine.with(id, incarnation).ok().flatten()
}

fn reuse(proof: &mut Option<Incarnation>, current: Option<Incarnation>) -> bool {
    if current.is_some() && *proof == current {
        true
    } else {
        *proof = None;
        false
    }
}

fn retain_proof(proof: &mut Option<Incarnation>, before: Option<Incarnation>, after: Option<Incarnation>, succeeded: bool) {
    *proof = if succeeded && before.is_some() && before == after { before } else { None };
}

/// The builder snapshot for a name or container id (id prefixes of 12+),
/// or none.
fn snapshot_for(engine: &Engine, key: &str) -> Option<BuilderSnapshot> {
    let key = key.trim_start_matches('/');
    engine
        .each(|c| (c.name == key || c.id == key || (key.len() >= 12 && c.id.starts_with(key))).then(|| snapshot(c)))
        .into_iter()
        .next()
}

fn find(engine: &Engine) -> Option<BuilderSnapshot> {
    snapshot_for(engine, &container_name())
}

/// What the engine holds against the managed pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assessment {
    /// No builder container.
    Fresh,
    /// ctrs-owned and created from the pinned image.
    Matching,
    /// ctrs-owned, stopped, created from something else.
    StaleStopped,
    /// ctrs-owned, running, created from something else.
    StaleRunning,
    /// ctrs-owned, paused, created from something else.
    StalePaused,
    /// A container of the builder's name without ctrs's builder label.
    Foreign,
}

fn classify(snap: Option<&BuilderSnapshot>) -> Assessment {
    let Some(s) = snap else { return Assessment::Fresh };
    if !s.owned {
        return Assessment::Foreign;
    }
    if s.image_id == managed().config && s.current_flags {
        return Assessment::Matching;
    }
    // A paused container is never in the replaceable set, whatever its
    // status says (the record could predate the status fix).
    if s.paused {
        return Assessment::StalePaused;
    }
    match s.status {
        Status::Running => Assessment::StaleRunning,
        _ => Assessment::StaleStopped,
    }
}

/// The actionable refusal for stale builders: what runs, what is pinned,
/// what to do. Reused by every admission gate.
fn stale_upgrade_error(s: &BuilderSnapshot, note: &str) -> Error {
    let m = managed();
    let run = buildkit_version_of(&s.image_id);
    let running = match (s.status, s.paused) {
        (Status::Running, true) => "paused",
        (Status::Running, false) => "running",
        _ => "stopped",
    };
    let image = &s.image_id[..19.min(s.image_id.len())];
    if s.image_id == m.config {
        return Error::Conflict(format!(
            "ctrs's builder is {running} the pinned BuildKit {PINNED_VERSION} with an older container configuration; {note}: stop it (docker stop {name}) and the next build recreates it. Existing work is unaffected",
            name = s.name,
        ));
    }
    Error::Conflict(format!(
        "ctrs's builder is {running} BuildKit {run} (image {image}), not the pinned {version} ({manifest}); {note}: stop it (docker stop {name}) and the next build replaces it with the pin. Existing work is unaffected",
        image = image,
        manifest = &m.manifest[..19],
        version = PINNED_VERSION,
        name = s.name,
    ))
}

fn foreign_error(s: &BuilderSnapshot) -> Error {
    Error::Conflict(format!(
        "container {name} ({id}) exists without ctrs's builder label ({label}=1); refusing to replace or start it: remove it yourself to let ctrs provision its builder, or select a different buildx builder for custom images",
        name = s.name,
        id = &s.id[..12.min(s.id.len())],
        label = LABEL,
    ))
}

// --- Settings ----------------------------------------------------------

fn settings_path() -> Option<std::path::PathBuf> {
    super::state_dir().ok().map(|d| d.join("builder.json"))
}

fn settings() -> Value {
    settings_path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

/// The disk the daemon's state is on, in bytes (0 if unknown).
fn disk_total() -> u64 {
    let Some(dir) = super::state_dir().ok().and_then(|d| std::ffi::CString::new(d.as_os_str().as_encoded_bytes()).ok()) else { return 0 };
    // SAFETY: statvfs fills the zeroed struct for a valid C path.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(dir.as_ptr(), &mut s) != 0 {
            return 0;
        }
        (s.f_blocks as u64).saturating_mul(s.f_frsize as u64)
    }
}

/// The build cache's default cap: a tenth of the disk, at most 20 GB.
fn default_cache(disk: u64) -> u64 {
    if disk == 0 { 20 * GB } else { (disk / 10).clamp(GB, 20 * GB) }
}

/// The build cache's cap in bytes: `CTRS_BUILD_CACHE_GB`, else Settings,
/// else [`default_cache`]. BuildKit's garbage collector keeps the cache under it.
pub fn cache_limit() -> u64 {
    let gb = std::env::var("CTRS_BUILD_CACHE_GB").ok().and_then(|v| v.parse::<u64>().ok()).or_else(|| settings()["cache_gb"].as_u64());
    gb.filter(|g| *g > 0).map_or_else(|| default_cache(disk_total()), |g| g * GB)
}

/// Seconds without a build before the builder stops: `CTRS_BUILDER_IDLE_SECS`,
/// else Settings, else five minutes. 0 keeps it running.
pub fn idle_secs() -> u64 {
    std::env::var("CTRS_BUILDER_IDLE_SECS").ok().and_then(|v| v.parse().ok()).or_else(|| settings()["idle_secs"].as_u64()).unwrap_or(300)
}

/// buildkitd.toml, written at each start: the garbage collector's limits.
/// BuildKit 0.17+ keys: the cache may use up to `maxUsedSpace`, and GC never
/// takes it below `reservedSpace`.
/// `registries` is the mirror's part (mirror.rs): ctrs's own images for `FROM`.
fn config_toml(limit: u64, registries: &str) -> String {
    format!(
        "# Written by ctrs each time its builder starts (Settings: the build cache's size).\n[worker.oci]\n  gc = true\n  maxUsedSpace = {limit}\n  reservedSpace = {}\n{registries}",
        limit / 4
    )
}

fn desired_json() -> Value {
    let m = managed();
    json!({
        "image": PINNED, "version": PINNED_VERSION, "emulator": PINNED_EMULATOR,
        "index_digest": m.index, "selected_manifest": m.manifest, "config_digest": m.config, "platform": m.os_arch,
        "source": "moby/buildkit tag v0.35.0 commit f55949dea4f03bb9d85b73e9afc9a609291289db (GitHub Actions run 43069750854, 2026-11-11)",
    })
}

fn actual_json(snap: &BuilderSnapshot) -> Value {
    let m = managed();
    json!({
        "present": true, "name": snap.name, "id": &snap.id[..12.min(snap.id.len())],
        "state": snap.status.as_str(), "paused": snap.paused,
        "owned": snap.owned, "image_ref": snap.image, "image_id": snap.image_id,
        "matches_desired": snap.image_id == m.config,
        "buildkit_version": buildkit_version_of(&snap.image_id),
        "emulator_version": emulator_version_of(&snap.image_id),
        "created": snap.created.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
    })
}

/// The local tag record, read-only and independent of the pin: a pull of
/// `moby/buildkit:buildx-stable-1` through ctrs writes this record, and it
/// may well name something other than the pinned image. Provisioning never
/// consults it; diagnostics report it so the drift is visible.
fn tag_json(engine: &Engine) -> Value {
    let record = tag_record_name();
    match engine.image(&record) {
        Ok(Some(i)) => json!({
            "record": record, "present": true, "image_id": i.config_digest,
            "matches_pin": i.config_digest == managed().config,
        }),
        Ok(None) => json!({"record": record, "present": false}),
        Err(e) => json!({"record": record, "present": false, "error": e.to_string()}),
    }
}

/// The bundled ARM64 emulator BuildKit ships inside the pinned image for
/// RUN steps with no host binfmt handler. Its presence is the difference
/// between "community builders usually fail on arm64 silently" and a crisp
/// capability error; the lifecycle runner injects faults against it in
/// disposable harness builder state.
const EMULATOR_PATH: &str = "/usr/bin/buildkit-qemu-aarch64";

/// Read-only probe: presence, executability and ELF magic. Nothing else is
/// read; nothing is mutated.
fn emulator_probe_script() -> String {
    format!(
        "p={EMULATOR_PATH}; [ -e \"$p\" ] || {{ echo missing; exit 0; }}; [ -x \"$p\" ] || {{ echo nonexec; exit 0; }}; m=$(head -c 4 \"$p\" | od -An -tx1 | tr -d ' \\n'); if [ \"$m\" = 7f454c46 ]; then echo ok; else echo corrupt; fi"
    )
}

fn emulator_absent(engine_name: &str, why: &str) -> Value {
    json!({
        "status": "absent",
        "reason": format!("{EMULATOR_PATH} {why}; arm64 RUN steps cannot start on a host without a binfmt handler"),
        "remediation": format!("rebuild the managed builder from the pinned image: docker stop {engine_name} && docker rm {engine_name}; the next build re-provisions it"),
    })
}

fn parse_emulator_probe(out: &str, engine_name: &str) -> Value {
    match out.lines().last().map(str::trim).unwrap_or("") {
        "ok" => json!({
            "status": "ok",
            "reason": "",
            "detail": "the builder's bundled aarch64 emulator is present, executable and an ELF binary",
        }),
        "missing" => emulator_absent(engine_name, "is missing"),
        "nonexec" => emulator_absent(engine_name, "is not executable"),
        "corrupt" => json!({
            "status": "unusable",
            "reason": format!("{EMULATOR_PATH} is not an ELF binary; arm64 RUN steps cannot start on a host without a binfmt handler"),
            "remediation": format!("rebuild the managed builder from the pinned image: docker stop {engine_name} && docker rm {engine_name}; the next build re-provisions it"),
        }),
        other => json!({
            "status": "unknown",
            "reason": format!("reading the builder's emulator state was inconclusive ({other:?})"),
            "remediation": format!("re-run GET /ctrs/builder while the builder is running (docker start {engine_name})"),
        }),
    }
}

/// Read-only probe of the managed builder. When the builder is not running
/// the emulator's state is not observable; nothing is started or changed.
fn capability_json(engine: &Engine, state: &str) -> Value {
    if state != "running" {
        return json!({
            "status": "unknown",
            "reason": format!("the builder is {state}; the bundled emulator is only observable while it is running (nothing was started or changed)"),
        });
    }
    let name = container_name();
    let script = emulator_probe_script();
    match engine.exec_capture(&name, &["sh", "-c", &script]) {
        Ok((_, out)) => parse_emulator_probe(&out, &name),
        Err(e) => json!({
            "status": "unknown",
            "reason": format!("the probe exec into the managed builder failed: {e:?}"),
            "remediation": format!("check `docker exec {name} sh -c 'test -x {EMULATOR_PATH}'` and re-run GET /ctrs/builder"),
        }),
    }
}

/// `GET /ctrs/builder`: the settings and the builder's state. Read-only:
/// never pulls, starts or mutates the builder. Identity fields report a
/// cryptographic match or the honest `unknown`/`pending`/`conflict`;
/// `capability` is observed from the builder while it is running and is
/// `unknown` otherwise.
pub fn settings_report(engine: &Engine) -> Value {
    let s = settings();
    let snap = find(engine);
    let state = snap.as_ref().map(|r| r.status.as_str()).unwrap_or("none");
    let assessment = classify(snap.as_ref());
    let (upgrade, upgrade_detail) = match assessment {
        Assessment::Fresh => ("none", ""),
        Assessment::Matching => ("none", ""),
        Assessment::StaleStopped => ("pending", "the next build replaces the stopped builder with the pin"),
        Assessment::StaleRunning | Assessment::StalePaused => (
            "pending",
            "the builder runs a stale image with live sessions: stop it (docker stop buildx_buildkit_ctrs-build0) and the next build replaces it with the pin",
        ),
        Assessment::Foreign => (
            "conflict",
            "the container exists without ctrs's builder label; remove it yourself to let ctrs provision, or use a separate buildx builder for custom images",
        ),
    };
    json!({
        "cache_gb": s["cache_gb"], "default_cache_gb": default_cache(disk_total()) / GB, "cache_limit": cache_limit(),
        "idle_secs": idle_secs(), "image": IMAGE, "container": container_name(), "volume": volume_name(), "state": state,
        "overridden": std::env::var_os("CTRS_BUILD_CACHE_GB").is_some() || std::env::var_os("CTRS_BUILDER_IDLE_SECS").is_some(),
        "desired": desired_json(),
        "actual": snap.as_ref().map(actual_json).unwrap_or_else(|| json!({"present": false})),
        "tag": tag_json(engine),
        "upgrade": upgrade, "upgrade_detail": upgrade_detail,
        "capability": capability_json(engine, state),
    })
}

/// `POST /ctrs/builder` `{"cache_gb": 20 | null, "idle_secs": 300}`: null or
/// 0 is the default cap. Used from the builder's next start.
pub fn set_settings(req: &Request) -> Result<(), Error> {
    let body: Value = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let mut s = settings();
    if !s.is_object() {
        s = json!({});
    }
    match &body["cache_gb"] {
        Value::Null if body.get("cache_gb").is_some() => s["cache_gb"] = Value::Null,
        Value::Null => {}
        v => {
            let gb = v.as_u64().filter(|g| *g <= 100_000).ok_or_else(|| Error::BadRequest("cache_gb must be a whole number of GB".into()))?;
            s["cache_gb"] = if gb == 0 { Value::Null } else { gb.into() };
        }
    }
    if !body["idle_secs"].is_null() {
        s["idle_secs"] = body["idle_secs"].as_u64().filter(|v| *v <= 7 * 86400).ok_or_else(|| Error::BadRequest("idle_secs must be 0 to 604800".into()))?.into();
    }
    let path = settings_path().ok_or_else(|| Error::Io(io::Error::other("HOME is not set")))?;
    let tmp = path.with_extension("json.tmp");
    super::write_private(&tmp, s.to_string().as_bytes()).and_then(|()| std::fs::rename(&tmp, &path)).map_err(Error::Io)
}

// --- The container -------------------------------------------------------

/// The tag record for the pin (visibility only; provisioning uses [`PINNED`]).
fn tag_record_name() -> String {
    Reference::parse(IMAGE).map(|r| r.short()).unwrap_or_else(|_| IMAGE.to_owned())
}

/// The pinned triple must match, byte for byte: index, selected manifest and
/// config digest, and the record's platform.
fn verify_pin_record(i: &ctrs_image::Image) -> Result<(), Error> {
    let m = managed();
    if i.index_digest.as_deref() != Some(m.index) {
        return Err(Error::Io(io::Error::other(format!("builder image record has index {}, want {}", i.index_digest.as_deref().unwrap_or("none"), m.index))));
    }
    if i.digest != m.manifest {
        return Err(Error::Io(io::Error::other(format!("builder image record has manifest {}, want {}", &i.digest[..19.min(i.digest.len())], &m.manifest[..19]))));
    }
    if i.config_digest != m.config {
        return Err(Error::Io(io::Error::other(format!("builder image record has config {}, want {}", &i.config_digest[..19.min(i.config_digest.len())], &m.config[..19]))));
    }
    if i.platform != m.os_arch {
        return Err(Error::Io(io::Error::other(format!("builder image record has platform {}, want {}", i.platform, m.os_arch))));
    }
    Ok(())
}

/// The config blob must hash to the manifest's config digest, and the layer
/// count must match the config's diff_ids.
fn verify_config_blob(engine: &Engine, i: &ctrs_image::Image) -> Result<(), Error> {
    let bytes = engine
        .store
        .read_config(&i.config_digest)
        .map_err(|e| Error::Io(io::Error::other(format!("reading the builder image config: {e}"))))?;
    let actual = ctrs_image::store::sha256_digest(&bytes);
    if actual != i.config_digest {
        return Err(Error::Io(io::Error::other(format!("builder image config hashes to {actual}, want {}", &i.config_digest[..19.min(i.config_digest.len())]))));
    }
    let cfg: Value = serde_json::from_slice(&bytes).map_err(|e| Error::Io(io::Error::other(format!("builder image config is not JSON: {e}"))))?;
    if let Some(n) = cfg["rootfs"]["diff_ids"].as_array().map(|a| a.len())
        && n != i.layers.len() {
            return Err(Error::Io(io::Error::other(format!("builder image config names {n} layers, the record has {}", i.layers.len()))));
        }
    if cfg["os"].as_str() != Some("linux") {
        return Err(Error::Io(io::Error::other(format!("builder image config has os {}, want linux", cfg["os"].as_str().unwrap_or("missing")))));
    }
    let arch = cfg["architecture"].as_str().unwrap_or_default();
    let want_arch = managed().os_arch.rsplit('/').next().unwrap_or("");
    if arch != want_arch {
        return Err(Error::Io(io::Error::other(format!("builder image config has architecture {arch}, want {want_arch}"))));
    }
    Ok(())
}

/// The pinned image, verified; no network. `Err` whenever the record or
/// its bytes do not check out — pure local verification, safe under any
/// boundary.
fn verified_pin(engine: &Engine) -> Result<ctrs_image::Image, Error> {
    let Some(i) = engine.image(PINNED)? else {
        return Err(Error::Io(io::Error::other(format!("the pinned builder image for {PINNED} is not in the store"))));
    };
    verify_pin_record(&i)?;
    verify_config_blob(engine, &i)?;
    Ok(i)
}

/// The pinned image, verified; pulled when missing or unusable. Registry
/// I/O — callers must invoke this outside [`ENSURE`]. A record that does
/// not verify is replaced by a fresh pull; if the pull fails, the previous
/// state (the record, the container, the volume) is untouched.
fn desired_image(engine: &Engine, say: &mut dyn FnMut(&str)) -> Result<ctrs_image::Image, Error> {
    if let Ok(i) = verified_pin(engine) {
        return Ok(i);
    }
    let _p = PULL.lock().unwrap_or_else(|e| e.into_inner());
    // Pulled meanwhile by whoever had the lock.
    if let Ok(i) = verified_pin(engine) {
        return Ok(i);
    }
    if engine.image(PINNED)?.is_some() {
        say(&format!("ctrs's builder image record for {PINNED} did not verify; pulling it again"));
    } else {
        say(&format!("Pulling {PINNED} for ctrs's builder"));
    }
    let reference = Reference::parse(PINNED).map_err(|e| Error::Io(io::Error::other(e.to_string())))?;
    let pulled = Client::new()
        .pull(&engine.store, &reference, &ctrs_image::Platform::host_linux(), &|_| {})
        .map_err(|e| Error::Io(io::Error::other(format!("pulling {PINNED}: {e}"))))?;
    verify_pin_record(&pulled)?;
    verify_config_blob(engine, &pulled)?;
    // Visibility under the tag buildx asks for; the builder itself runs
    // from the digest reference.
    let name = tag_record_name();
    engine.store.put_image(ctrs_image::Image { name: name.clone(), ..pulled.clone() })?;
    engine.emit_image("pull", pulled.identity(), &name);
    Ok(pulled)
}

/// buildx's docker-container driver's buildkitd flags. buildkitd then
/// listens on its unix socket alone, which only the container's own
/// processes and execs reach.
const BUILDKITD_FLAGS: [&str; 1] = ["--allow-insecure-entitlement=network.host"];

/// The body of the builder's create: what buildx's docker-container driver
/// makes (privileged, the state volume at /var/lib/buildkit, the same
/// buildkitd flag), without a restart policy, since it starts on demand.
fn create_body() -> Value {
    json!({
        "Image": PINNED,
        "Cmd": BUILDKITD_FLAGS,
        "Labels": {LABEL: "1"},
        "HostConfig": {
            "Privileged": true,
            "Mounts": [{"Type": "volume", "Source": volume_name(), "Target": "/var/lib/buildkit"}],
            "RestartPolicy": {"Name": "no"},
        },
    })
}

/// What a start/create request should do with the builder.
pub enum BuilderBoot {
    /// Not the managed builder, or already the pinned one: proceed.
    Clean,
    /// The stopped builder was replaced with the pin while this request was
    /// in flight; the id the caller holds no longer exists.
    Replaced,
    /// The builder is stale or foreign, or its config could not be
    /// written; the caller must refuse the request.
    Conflict(Error),
}

/// ENSURE held by the caller. Creates the builder container from the
/// verified pinned image. The pin is verified locally under the boundary
/// (pure disk, no registry I/O): a caller that skipped the pre-boundary
/// check — e.g. a stopped builder that flipped stale mid-request — still
/// cannot create from an unverified store record.
fn create_locked(engine: &Engine, _say: &mut dyn FnMut(&str)) -> Result<String, Error> {
    verified_pin(engine)?;
    let name = container_name();
    if find(engine).is_some() {
        return Err(Error::Conflict(format!("ctrs's builder ({name}) already exists")));
    }
    let req = Request::internal("POST", "/containers/create", &[("name", &name)], create_body().to_string().into_bytes());
    let made = match api::create(&req, engine) {
        Ok(v) => v,
        Err(e) => {
            crate::diag::warn!("builder create rejected", name = name.as_str(), error = format!("{e:?}"), body = create_body().to_string());
            return Err(e);
        }
    };
    crate::diag::info!("builder created", name = name);
    let id = made["Id"].as_str().unwrap_or_default().to_owned();
    write_config(engine, &id)?;
    Ok(id)
}

/// Replaces a stopped, ctrs-owned, stale builder with the pinned image.
/// The pin is pulled and verified BEFORE anything is removed; a failure
/// leaves the previous state untouched. Registry I/O — callers must not
/// hold [`ENSURE`] while this pulls. Returns the new container id.
fn replace_stale(engine: &Engine, say: &mut dyn FnMut(&str)) -> Result<String, Error> {
    desired_image(engine, say)?;
    let _g = ENSURE.lock().unwrap_or_else(|e| e.into_inner());
    // Recheck under the boundary: somebody may have replaced it meanwhile.
    let Some(now) = find(engine) else {
        return create_locked(engine, say);
    };
    match classify(Some(&now)) {
        Assessment::Matching => return Ok(now.id),
        Assessment::StaleStopped => {
            verified_pin(engine)?;
        }
        Assessment::Foreign => return Err(foreign_error(&now)),
        Assessment::StaleRunning | Assessment::StalePaused => return Err(stale_upgrade_error(&now, "an upgrade is already in flight")),
        Assessment::Fresh => return create_locked(engine, say),
    }
    engine.remove(&now.id, true, false)?;
    create_locked(engine, say)
}

/// Whether a request targeting this id concerns the managed builder.
fn is_managed_key(engine: &Engine, key: &str) -> Option<BuilderSnapshot> {
    let rec = snapshot_for(engine, key)?;
    (rec.name == container_name()).then_some(rec)
}

/// `POST /containers/<builder>/start` (and `restart`) from buildx: write
/// the config when it is already the pinned one; replace a stopped stale
/// builder with the pin under the same boundary as classic starts; refuse
/// everything else actionably. Never touches a running or paused builder.
pub fn before_start(engine: &Engine, key: &str) -> BuilderBoot {
    let Some(rec) = is_managed_key(engine, key) else {
        return BuilderBoot::Clean;
    };
    match classify(Some(&rec)) {
        Assessment::Matching | Assessment::Fresh => match write_config(engine, &rec.id) {
            Ok(()) => BuilderBoot::Clean,
            Err(e) => BuilderBoot::Conflict(e),
        },
        Assessment::StaleStopped => match replace_stale(engine, &mut |_| {}) {
            Ok(_) => BuilderBoot::Replaced,
            Err(e) => BuilderBoot::Conflict(e),
        },
        Assessment::StaleRunning | Assessment::StalePaused => {
            BuilderBoot::Conflict(stale_upgrade_error(&rec, "new work is refused"))
        }
        Assessment::Foreign => BuilderBoot::Conflict(foreign_error(&rec)),
    }
}

/// New sessions against the managed builder are refused while it is stale
/// or foreign; draining sessions are untouched. `None` = proceed.
pub fn exec_session_gate(engine: &Engine, key: &str) -> Option<Error> {
    let rec = is_managed_key(engine, key)?;
    match classify(Some(&rec)) {
        Assessment::Matching | Assessment::Fresh => None,
        Assessment::StaleStopped => Some(Error::Conflict(
            "ctrs's builder is stopped and stale; the next build replaces it; retry".to_string(),
        )),
        Assessment::StaleRunning | Assessment::StalePaused => {
            Some(stale_upgrade_error(&rec, "new sessions are refused"))
        }
        Assessment::Foreign => Some(foreign_error(&rec)),
    }
}

/// The garbage collector's limits and this daemon's mirror, for
/// buildkitd's next start. A builder started on an older file pushes to
/// another daemon's mirror port and every build fails, so a write that
/// still fails after the guest's first moments refuses the start.
fn write_config(engine: &Engine, id: &str) -> Result<(), Error> {
    let archive = tar(&[("buildkit/", None), ("buildkit/buildkitd.toml", Some(config_toml(cache_limit(), &super::mirror::config(engine)).as_bytes()))]);
    let deadline = Instant::now() + CONFIG_WRITE_WINDOW;
    loop {
        match copy_in(engine, id, "/etc", &mut io::Cursor::new(&archive)) {
            Ok(()) => break,
            Err(Error::Io(e)) if Instant::now() < deadline => {
                crate::diag::debug!("builder config write retried", error = e);
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                crate::diag::warn!("builder config not written", error = format!("{e:?}"));
                return Err(e);
            }
        }
    }
    if ctrs_vmm::rosetta_enabled() {
        hide_amd64_qemu(engine, id);
    }
    Ok(())
}

/// How long a config write is retried: a copy right after the VM boots can
/// be reset before the guest's copy service answers.
const CONFIG_WRITE_WINDOW: Duration = Duration::from_secs(3);

/// BuildKit's x86-64 emulator, which it runs amd64 build steps under when it
/// thinks the machine can't run them itself.
const AMD64_QEMU: &str = "buildkit-qemu-x86_64";

/// With Rosetta shared into the VM, amd64 build steps run through Rosetta,
/// as `docker run --platform linux/amd64` does. BuildKit decides whether
/// amd64 runs natively by starting a tiny amd64 program in an empty chroot,
/// where Rosetta can't start (it needs `/proc/self/exe`), so it would run
/// every amd64 step under its own QEMU instead: much slower, and some
/// programs crash there (Bun aborts with "MemoryExhaustion"). With no
/// executable emulator BuildKit runs the step directly, and the kernel
/// hands it to Rosetta, which works inside the step's container. Other
/// platforms (arm/v7, riscv64…) keep their emulators. An empty file, not
/// executable, takes the emulator's place, so builders made before this
/// change get it too.
fn hide_amd64_qemu(engine: &Engine, id: &str) {
    let archive = tar(&[(AMD64_QEMU, Some(&[]))]);
    if let Err(e) = copy_in(engine, id, "/usr/bin", &mut io::Cursor::new(archive)) {
        crate::diag::warn!("builder amd64 emulator not hidden", error = format!("{e:?}"));
    }
}

/// `POST /containers/create` for the builder's name, from buildx when it
/// first builds (its docker-container driver makes the container itself):
/// the daemon makes its own instead, as buildx would but without a restart
/// policy and with today's config, and buildx then starts and uses it.
/// Only a build makes it: buildx looking the container up (`docker buildx
/// ls`, `inspect`, the window's Builds view) makes and pulls nothing, so a
/// fresh ctrs has no builder, image or cache volume until the first build.
/// None for any other name, for a builder that is present and usable, or
/// when the builder exists as buildx will find it (the usual 409).
pub fn create_for_buildx(engine: &Engine, name: Option<&str>) -> Option<Result<Value, Error>> {
    if name.map(|n| n.trim_start_matches('/')) != Some(container_name().as_str()) {
        return None;
    }
    // Registry I/O outside [`ENSURE`]; the state is rechecked under it.
    if matches!(classify(find(engine).as_ref()), Assessment::Fresh | Assessment::StaleStopped)
        && let Err(e) = desired_image(engine, &mut |_| {}) {
            return Some(Err(e));
        }
    let _g = ENSURE.lock().unwrap_or_else(|e| e.into_inner());
    let now = find(engine);
    let outcome = match classify(now.as_ref()) {
        Assessment::Fresh => create_locked(engine, &mut |_| {}).map(|id| json!({"Id": id, "Warnings": []})),
        Assessment::StaleStopped => {
            // The pin is pulled and verified outside the boundary; verify it
            // again locally under it (a stop may have flipped a stale running
            // builder to stale stopped meanwhile). Removal and recreation
            // are atomic under the boundary.
            let rec = now.expect("StaleStopped has a record");
            if let Err(e) = verified_pin(engine) {
                return Some(Err(e));
            }
            engine.remove(&rec.id, true, false).and_then(|()| create_locked(engine, &mut |_| {})).map(|id| json!({"Id": id, "Warnings": []}))
        }
        Assessment::Matching => return None,
        Assessment::StaleRunning | Assessment::StalePaused => {
            // buildx would otherwise report a bare "container name already
            // in use": give it the actionable version.
            Err(stale_upgrade_error(&now.expect("stale has a record"), "new work is refused"))
        }
        Assessment::Foreign => Err(foreign_error(&now.expect("Foreign has a record"))),
    };
    Some(outcome)
}

/// The builder id, ensured running, for the h2c `/grpc` and `/session`
/// endpoints (buildgrpc.rs). Same pin and lifecycle gates as classic
/// builds; the caller reaches buildkitd's TCP listener itself.
fn ensure_for_driver(engine: &Engine) -> Result<String, Error> {
    ensure_running(engine, &mut |_| {})
}

/// The builder, made if need be, started and answering. `say` hears what
/// takes a while (a pull, a start).
fn ensure_running(engine: &Engine, say: &mut dyn FnMut(&str)) -> Result<String, Error> {
    // Registry I/O outside the boundary, only when the pin is needed.
    if matches!(classify(find(engine).as_ref()), Assessment::Fresh | Assessment::StaleStopped) {
        desired_image(engine, say)?;
    }
    let mut proof = ENSURE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec0) = find(engine) else {
        *proof = None;
        // Still fresh under the boundary.
        let id = create_locked(engine, say)?;
        return start_or_resume(engine, &id, say, &mut proof);
    };
    match classify(Some(&rec0)) {
        Assessment::Matching => start_or_resume(engine, &rec0.id, say, &mut proof),
        Assessment::StaleStopped => {
            *proof = None;
            // The pin was pulled and verified outside the boundary; verify it
            // again locally under it (a concurrent stop may have flipped a
            // stale running builder to stale stopped meanwhile).
            verified_pin(engine)?;
            engine.remove(&rec0.id, true, false)?;
            let id = create_locked(engine, say)?;
            start_or_resume(engine, &id, say, &mut proof)
        }
        Assessment::StaleRunning | Assessment::StalePaused => { *proof = None; Err(stale_upgrade_error(&rec0, "new builds are refused")) },
        Assessment::Foreign => { *proof = None; Err(foreign_error(&rec0)) },
        Assessment::Fresh => {
            // The record vanished between the check and the boundary; treat as fresh.
            let id = create_locked(engine, say)?;
            start_or_resume(engine, &id, say, &mut proof)
        }
    }
}

/// Starts (or resumes) the builder and waits for it to answer; shared by
/// the fresh-create and matching paths.
fn start_or_resume(engine: &Engine, id: &str, say: &mut dyn FnMut(&str), proof: &mut Option<Incarnation>) -> Result<String, Error> {
    if reuse(proof, current_incarnation(engine, id)) {
        LAST_USE.store(now_secs(), Ordering::Relaxed);
        return Ok(id.to_owned());
    }
    let needs_start = engine.with(id, |c| c.status != Status::Running).unwrap_or(true);
    if needs_start {
        write_config(engine, id)?;
        say("Starting ctrs's builder (BuildKit)");
        engine.start(id)?;
    } else {
        engine.resume(id)?;
    }
    let id = id.to_owned();
    LAST_USE.store(now_secs(), Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let before = current_incarnation(engine, &id);
        let succeeded = matches!(engine.exec_capture(&id, &["buildctl", "debug", "workers"]), Ok((0, _)));
        retain_proof(proof, before, current_incarnation(engine, &id), succeeded);
        if succeeded {
            return Ok(id);
        }
        if find(engine).is_none_or(|r| r.status != Status::Running) || Instant::now() > deadline {
            let text: Vec<u8> = engine.logs(&id, false).ok().flatten().map(|l| l.past.tail(Some(5)).flat_map(|r| r.data).collect()).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let tail: Vec<&str> = text.lines().collect();
            return Err(Error::Io(io::Error::other(format!("ctrs's builder (BuildKit) did not start: {}", tail.join(" / ")))));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn idle_expired(now: u64, last_use: u64, idle: u64) -> bool {
    idle != 0 && last_use != 0 && now.saturating_sub(last_use) >= idle
}

/// Pauses the builder once it has been idle [`idle_secs`]: no build here,
/// no exec in it (buildx's dial-stdio while it builds). Never wakes the VM.
pub fn watch(engine: Arc<Engine>) {
    super::mirror::start(&engine);
    let me = Arc::downgrade(&engine);
    drop(engine);
    let _ = std::thread::Builder::new().name("ctrs-builder-idle".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_secs(15));
        let Some(engine) = me.upgrade() else { return };
        let idle = idle_secs();
        let Some(snap) = find(&engine) else {
            LAST_USE.store(0, Ordering::Relaxed);
            continue;
        };
        if snap.status != Status::Running {
            LAST_USE.store(0, Ordering::Relaxed);
            continue;
        }
        // A stale or foreign builder is never paused under the owner's work;
        // keeping it running is the pending-upgrade contract's business.
        if classify(Some(&snap)) != Assessment::Matching {
            LAST_USE.store(0, Ordering::Relaxed);
            continue;
        }
        let id = snap.id;
        // Paused already: once something resumes it, it gets a full idle
        // time again (counted from the first look at it running).
        if engine.is_paused(&id) {
            LAST_USE.store(0, Ordering::Relaxed);
            continue;
        }
        let now = now_secs();
        let busy = || BUILDS.load(Ordering::Relaxed) > 0 || engine.running_execs(&id) > 0;
        if idle == 0 || busy() || LAST_USE.load(Ordering::Relaxed) == 0 {
            LAST_USE.store(now, Ordering::Relaxed);
            continue;
        }
        if now.saturating_sub(LAST_USE.load(Ordering::Relaxed)) < idle {
            continue;
        }
        let mut proof = ENSURE.lock().unwrap_or_else(|e| e.into_inner());
        if busy() || !idle_expired(now_secs(), LAST_USE.load(Ordering::Relaxed), idle) {
            continue;
        }
        *proof = None;
        crate::diag::info!("builder idle, pausing it", secs = idle);
        if let Err(e) = engine.pause_idle_builder(&id) {
            crate::diag::warn!("builder did not pause", error = format!("{e:?}"));
        }
        LAST_USE.store(0, Ordering::Relaxed);
    });
}

/// A build in progress, for the idle watch.
struct Busy;

impl Busy {
    fn new() -> Busy {
        BUILDS.fetch_add(1, Ordering::Relaxed);
        Busy
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        LAST_USE.store(now_secs(), Ordering::Relaxed);
        BUILDS.fetch_sub(1, Ordering::Relaxed);
    }
}

// --- In and out of the container -------------------------------------------

/// A connection to the builder's buildkitd, made as buildx's
/// docker-container driver makes one: `buildctl dial-stdio` in the
/// container, its stdin and stdout the stream. It is an exec while open,
/// so the idle watch leaves the builder running under it.
pub(super) struct BuildkitConn {
    pub stream: UnixStream,
    engine: Arc<Engine>,
    exec: String,
    pumps: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for BuildkitConn {
    /// Ends the connection: the client side closes, the exec is killed so
    /// its output ends, and both pumps are joined.
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if self.engine.with_exec(&self.exec, |e| e.running).unwrap_or(false)
            && let Ok(vm) = self.engine.vm()
        {
            let _ = vm.kill(&self.exec, libc::SIGKILL as u32);
        }
        for pump in self.pumps.drain(..) {
            let _ = pump.join();
        }
        self.engine.forget_exec(&self.exec);
    }
}

pub(super) fn dial(engine: &Arc<Engine>) -> Result<BuildkitConn, Error> {
    let id = ensure_for_driver(engine)?;
    let (ours, theirs) = buildkit_pair()?;
    let exec = engine.exec_create(&id, internal_exec(&["buildctl".into(), "dial-stdio".into()], true, Vec::new()))?;
    let rx = match engine.exec_start(&exec, Reader::Engine) {
        Ok((_, rx)) => rx,
        Err(e) => {
            engine.forget_exec(&exec);
            return Err(e);
        }
    };
    let mut conn = BuildkitConn { stream: ours, engine: engine.clone(), exec: exec.clone(), pumps: Vec::with_capacity(2) };
    let mut from_client = theirs.try_clone()?;
    let (input, input_exec) = (engine.clone(), exec.clone());
    conn.pumps.push(std::thread::Builder::new().name("ctrs-buildkit-in".into()).spawn(move || {
        let mut buf = vec![0u8; ctrs_proto::MAX_OUTPUT_CHUNK];
        loop {
            api::wait_readable(&from_client);
            match from_client.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if input.input(&input_exec, &buf[..n]).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = input.close_stdin(&input_exec);
    })?);
    let output = engine.clone();
    conn.pumps.push(std::thread::Builder::new().name("ctrs-buildkit-out".into()).spawn(move || {
        let mut to_client = theirs;
        let mut stderr = Vec::new();
        let mut client_gone = false;
        for (stream, data) in rx {
            match stream {
                Stream::Stdout if !client_gone => client_gone = io::Write::write_all(&mut to_client, &data).is_err(),
                Stream::Stdout => {}
                Stream::Stderr => stderr.extend_from_slice(&data[..data.len().min(4096usize.saturating_sub(stderr.len()))]),
            }
        }
        let _ = to_client.shutdown(std::net::Shutdown::Write);
        let code = output.with_exec(&exec, |e| e.exit_code.unwrap_or(-1)).unwrap_or(-1);
        output.forget_exec(&exec);
        if code != 0 && code != 128 + libc::SIGKILL && !stderr.is_empty() {
            crate::diag::warn!("buildctl dial-stdio ended", code = code, stderr = String::from_utf8_lossy(&stderr).trim());
        }
    })?);
    Ok(conn)
}

/// Room in each direction of the pair between a buildkitd connection and its
/// dial-stdio exec: one stdin window of bytes. macOS gives a Unix socket pair
/// 8 KiB, so a build context crossed it 8 KiB at a time, each piece a thread
/// handoff and its own message to the guest.
const PAIR_BUFFER: libc::c_int = ctrs_proto::INPUT_WINDOW as libc::c_int;

fn buildkit_pair() -> io::Result<(UnixStream, UnixStream)> {
    let (ours, theirs) = UnixStream::pair()?;
    for end in [&ours, &theirs] {
        for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
            // SAFETY: setsockopt with an int of the stated size on a socket we own.
            let rc = unsafe { libc::setsockopt(std::os::fd::AsRawFd::as_raw_fd(end), libc::SOL_SOCKET, opt, (&PAIR_BUFFER as *const libc::c_int).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
            if rc != 0 {
                crate::diag::warn!("buildkit socket buffer refused", option = opt, error = io::Error::last_os_error());
            }
        }
    }
    Ok((ours, theirs))
}

fn internal_exec(argv: &[String], stdin: bool, env: Vec<String>) -> ExecConfig {
    ExecConfig { console_size: None, argv: argv.to_vec(), env, cwd: "/".into(), user: String::new(), tty: false, stdin, privileged: true, internal: true, detach_keys: Vec::new() }
}

/// A tar archive, as `docker cp` takes it, from (path, contents) entries; a
/// path ending in `/` with no contents is a directory.
fn tar(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in entries {
        let mut h = [0u8; 512];
        let field = |h: &mut [u8; 512], at: usize, len: usize, v: &[u8]| h[at..at + v.len().min(len)].copy_from_slice(&v[..v.len().min(len)]);
        field(&mut h, 0, 100, name.as_bytes());
        let size = data.map_or(0, <[u8]>::len);
        field(&mut h, 100, 8, if data.is_some() { b"0000644\0" } else { b"0000755\0" });
        field(&mut h, 108, 8, b"0000000\0");
        field(&mut h, 116, 8, b"0000000\0");
        field(&mut h, 124, 12, format!("{size:011o}\0").as_bytes());
        field(&mut h, 136, 12, format!("{:011o}\0", now_secs()).as_bytes());
        field(&mut h, 148, 8, b"        ");
        h[156] = if data.is_some() { b'0' } else { b'5' };
        field(&mut h, 257, 8, b"ustar\x0000");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        field(&mut h, 148, 8, format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        if let Some(d) = data {
            out.extend_from_slice(d);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// Unpacks a tar archive into a directory of the container, as `docker cp` does.
fn copy_in(engine: &Engine, id: &str, path: &str, archive: &mut dyn Read) -> Result<(), Error> {
    let stream = engine.copy(id, ctrs_proto::copy_op::IN, path, ctrs_proto::copy_flags::CHUNKED, super::engine::CopyOwner::Archive)?;
    let mut to_guest = std::fs::File::from(stream.fd.try_clone()?);
    api::send_chunks(archive, &mut to_guest)?;
    let mut from_guest = std::fs::File::from(stream.fd.try_clone()?);
    let frame = api::guest_frame(&mut from_guest)?;
    match ctrs_proto::decode(&frame) {
        Ok(ctrs_proto::Msg::CopyDone) => Ok(()),
        Ok(ctrs_proto::Msg::Error(m)) => Err(api::copy_error(m)),
        Ok(other) => Err(Error::Io(io::Error::other(format!("unexpected copy reply: {other:?}")))),
        Err(e) => Err(Error::Io(io::Error::other(format!("bad copy reply: {e:?}")))),
    }
}

/// Runs a command in the container with `input` as its stdin; returns its
/// exit code and output.
fn exec_with_input(engine: &Engine, id: &str, argv: &[String], input: &mut dyn Read) -> Result<(i32, String), Error> {
    let exec = engine.exec_create(id, internal_exec(argv, true, Vec::new()))?;
    let (_, rx) = engine.exec_start(&exec, Reader::Engine)?;
    // Output is read while input is sent: the output queue is bounded, so a
    // command that writes before it has read all its input would otherwise
    // wait for a reader that is still sending.
    let out = std::thread::scope(|s| {
        let output = s.spawn(move || {
            let mut rx = rx;
            let out: Vec<u8> = rx.by_ref().flat_map(|(_, d)| d).collect();
            (out, rx.cut())
        });
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match input.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if engine.input(&exec, &buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = engine.close_stdin(&exec);
        output.join().unwrap_or_default()
    });
    let code = engine.with_exec(&exec, |e| e.exit_code.unwrap_or(-1)).unwrap_or(-1);
    engine.forget_exec(&exec);
    let (out, cut) = out;
    if cut {
        return Err(Error::Internal(format!("the output of {} was cut short", argv.join(" "))));
    }
    Ok((code, String::from_utf8_lossy(&out).into_owned()))
}

fn run_ok(engine: &Engine, id: &str, argv: &[&str]) -> Result<(), String> {
    match engine.exec_capture(id, argv) {
        Ok((0, _)) => Ok(()),
        Ok((code, out)) => Err(format!("{} failed ({code}): {}", argv.join(" "), out.trim())),
        Err(e) => Err(format!("{e:?}")),
    }
}

// --- POST /build -----------------------------------------------------------

/// What `POST /build` asks for, from its query.
#[derive(Debug, Default, PartialEq)]
struct Options {
    tags: Vec<String>,
    /// The Dockerfile's path in the context (or the remote).
    dockerfile: String,
    remote: Option<String>,
    target: String,
    build_args: Vec<(String, String)>,
    labels: Vec<(String, String)>,
    no_cache: bool,
    pull: bool,
    platform: String,
    /// `host` or `none`; empty for the default network.
    network: String,
    /// `name=ip`, as BuildKit's frontend takes them.
    extra_hosts: Vec<String>,
    shm_size: u64,
    ulimits: Vec<String>,
    cache_from: Vec<String>,
    quiet: bool,
    /// `buildid`, which `POST /build/cancel?id=` names.
    build_id: String,
}

fn json_query(req: &Request, key: &str) -> Result<Value, Error> {
    match req.query(key).filter(|v| !v.is_empty()) {
        None => Ok(Value::Null),
        Some(v) => serde_json::from_str(v).map_err(|e| Error::BadRequest(format!("invalid {key}: {e}"))),
    }
}

/// `a/b/Dockerfile` stays; a leading `./` or `/` goes; `..` is refused.
fn clean_path(p: &str) -> Result<String, Error> {
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    if parts.contains(&"..") {
        return Err(Error::BadRequest(format!("the Dockerfile ({p}) must be within the build context")));
    }
    Ok(parts.join("/"))
}

impl Options {
    fn parse(req: &Request) -> Result<Options, Error> {
        if req.query("version") == Some("2") {
            return Err(Error::BadRequest(
                "ctrs builds with the classic builder API (version 1): BuildKit sessions go to ctrs's builder through buildx (docker buildx use ctrs-build)".into(),
            ));
        }
        let mut tags = Vec::new();
        for t in req.queries("t").filter(|t| !t.is_empty()) {
            let r = Reference::parse(t).map_err(|e| Error::BadRequest(e.to_string()))?;
            if r.is_digest() {
                return Err(Error::BadRequest("build tag cannot contain a digest".into()));
            }
            tags.push(r.short());
        }
        let pairs = |v: Value| -> Vec<(String, String)> {
            let mut out: Vec<(String, String)> = v.as_object().into_iter().flatten().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned()))).collect();
            out.sort();
            out
        };
        let network = match req.query("networkmode").unwrap_or_default() {
            "" | "default" | "bridge" => String::new(),
            m @ ("host" | "none") => m.to_owned(),
            m => return Err(Error::BadRequest(format!("network mode \"{m}\" not supported by buildkit"))),
        };
        let platform = match req.query("platform").filter(|p| !p.is_empty()) {
            None => String::new(),
            Some(p) => match ctrs_image::Platform::parse(p) {
                Some(p) => p.to_string(),
                None => return Err(Error::BadRequest(format!("invalid platform {p:?}: want os/arch (e.g. linux/arm64, linux/amd64)"))),
            },
        };
        let mut extra_hosts = Vec::new();
        for h in req.queries("extrahosts").flat_map(|h| h.split(',')).map(str::trim).filter(|h| !h.is_empty()) {
            let (name, ip) = h.split_once(':').or_else(|| h.split_once('=')).ok_or_else(|| Error::BadRequest(format!("invalid extra host {h}: name:ip")))?;
            let ip = if ip == "host-gateway" { super::ports::HOST_ADDR } else { ip };
            extra_hosts.push(format!("{name}={ip}"));
        }
        let ulimits = json_query(req, "ulimits")?
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|u| Some(format!("{}={}:{}", u["Name"].as_str()?, u["Soft"].as_i64()?, u["Hard"].as_i64()?)))
            .collect();
        let cache_from = json_query(req, "cachefrom")?.as_array().into_iter().flatten().filter_map(|c| c.as_str().map(str::to_owned)).filter(|c| !c.is_empty()).collect();
        let dockerfile = clean_path(req.query("dockerfile").filter(|d| !d.is_empty()).unwrap_or("Dockerfile"))?;
        Ok(Options {
            tags,
            dockerfile: if dockerfile.is_empty() { "Dockerfile".into() } else { dockerfile },
            remote: req.query("remote").filter(|r| !r.is_empty()).map(str::to_owned),
            target: req.query("target").unwrap_or_default().to_owned(),
            build_args: pairs(json_query(req, "buildargs")?),
            labels: pairs(json_query(req, "labels")?),
            no_cache: req.flag("nocache"),
            pull: req.flag("pull"),
            platform,
            network,
            extra_hosts,
            shm_size: req.query("shmsize").and_then(|s| s.parse().ok()).unwrap_or(0),
            ulimits,
            cache_from,
            quiet: req.flag("q"),
            build_id: req.query("buildid").unwrap_or_default().to_owned(),
        })
    }

    /// `buildctl build …` for a context unpacked at `dir/context`.
    /// `push` is the registry ref the image exporter pushes to instead
    /// of streaming an archive (the mirror ingests it blob-by-blob, so
    /// unchanged base layers never cross the link again).
    fn argv(&self, dir: &str, push: Option<&str>) -> Vec<String> {
        let mut a: Vec<String> = ["buildctl", "build", "--progress", "plain", "--frontend", "dockerfile.v0"].map(str::to_owned).to_vec();
        let mut opt = |s: String| {
            a.push("--opt".into());
            a.push(s);
        };
        match &self.remote {
            Some(url) => {
                opt(format!("context={url}"));
                opt(format!("filename={}", self.dockerfile));
            }
            None => opt(format!("filename={}", self.dockerfile.rsplit('/').next().unwrap_or(&self.dockerfile))),
        }
        if !self.target.is_empty() {
            opt(format!("target={}", self.target));
        }
        for (k, v) in &self.build_args {
            opt(format!("build-arg:{k}={v}"));
        }
        for (k, v) in &self.labels {
            opt(format!("label:{k}={v}"));
        }
        if self.pull {
            opt("image-resolve-mode=pull".into());
        }
        if !self.platform.is_empty() {
            opt(format!("platform={}", self.platform));
        }
        if !self.network.is_empty() {
            opt(format!("force-network-mode={}", self.network));
        }
        if !self.extra_hosts.is_empty() {
            opt(format!("add-hosts={}", self.extra_hosts.join(",")));
        }
        if self.shm_size > 0 {
            opt(format!("shm-size={}", self.shm_size));
        }
        if !self.ulimits.is_empty() {
            opt(format!("ulimit={}", self.ulimits.join(",")));
        }
        if self.remote.is_none() {
            let (sub, _) = self.dockerfile.rsplit_once('/').unwrap_or(("", ""));
            a.extend(["--local".into(), format!("context={dir}/context"), "--local".into()]);
            a.push(if sub.is_empty() { format!("dockerfile={dir}/context") } else { format!("dockerfile={dir}/context/{sub}") });
        }
        if self.network == "host" {
            a.extend(["--allow".into(), "network.host".into()]);
        }
        if self.no_cache {
            a.push("--no-cache".into());
        }
        for c in &self.cache_from {
            a.extend(["--import-cache".into(), format!("type=registry,ref={c}")]);
        }
        // The image goes to the mirror's push endpoint when it listens
        // (blob-deduped ingest); otherwise an archive on stdout, which
        // the daemon loads into ctrs's store. Names are quoted, the CSV
        // way, since there may be several.
        a.push("--output".into());
        a.push(match push {
            Some(r) => format!("type=image,\"name={r}\",push=true"),
            None if self.tags.is_empty() => "type=docker,dest=-".into(),
            None => format!("type=docker,\"name={}\",dest=-", self.tags.join(",")),
        });
        a
    }
}

/// The CLI's `X-Registry-Config` (base64 JSON: server → {username,
/// password, identitytoken, …}) as a docker config.json for buildctl.
fn registry_config(header: &str) -> Option<Vec<u8>> {
    let raw = ctrs_image::b64::decode(header)?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    let mut auths = serde_json::Map::new();
    for (server, a) in v.as_object()? {
        let mut e = serde_json::Map::new();
        if let (Some(u), Some(p)) = (a["username"].as_str(), a["password"].as_str()) {
            e.insert("auth".into(), ctrs_image::b64::encode(format!("{u}:{p}").as_bytes()).into());
        } else if let Some(t) = a["auth"].as_str().filter(|t| !t.is_empty()) {
            e.insert("auth".into(), t.into());
        }
        if let Some(t) = a["identitytoken"].as_str().filter(|t| !t.is_empty()) {
            e.insert("identitytoken".into(), t.into());
        }
        if !e.is_empty() {
            auths.insert(server.clone(), Value::Object(e));
        }
    }
    (!auths.is_empty()).then(|| json!({"auths": auths}).to_string().into_bytes())
}

/// Docker's JSON progress lines, chunked to the client. A client that has
/// gone stops the writing, not the build's cleanup.
struct Out<'a> {
    w: &'a mut UnixStream,
    broken: bool,
}

impl Out<'_> {
    fn line(&mut self, v: Value) {
        if !self.broken && http::chunk(self.w, format!("{v}\r\n").as_bytes()).is_err() {
            self.broken = true;
        }
    }

    fn stream(&mut self, text: &str) {
        self.line(json!({"stream": text}));
    }
}

/// Reads what arrives on a channel, in order, until its senders are gone.
struct ChanReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    at: usize,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.at == self.buf.len() {
            match self.rx.recv() {
                Ok(b) => (self.buf, self.at) = (b, 0),
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// What a context body is, from its first bytes.
#[derive(Debug, PartialEq)]
enum Context {
    Tar,
    /// tar's flag to read it: `-z`, `-j`, `-J`.
    Compressed(&'static str),
    Zstd,
    /// Not an archive: the Dockerfile itself (`docker build - < Dockerfile`
    /// from an SDK), as Docker takes it.
    Dockerfile,
}

fn sniff(head: &[u8]) -> Context {
    match head {
        [0x1f, 0x8b, ..] => Context::Compressed("-z"),
        [b'B', b'Z', b'h', ..] => Context::Compressed("-j"),
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Context::Compressed("-J"),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Context::Zstd,
        // Every tar Docker clients write is ustar or PAX (`ustar` at 257);
        // an empty body is an empty context.
        h if h.is_empty() || h.get(257..262) == Some(b"ustar") => Context::Tar,
        _ => Context::Dockerfile,
    }
}

/// `POST /build`: the classic builder API, run in the managed BuildKit.
pub fn build(req: &Request, engine: &Arc<Engine>, w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    http::close_after_answer();
    let mut o = match Options::parse(req) {
        Ok(o) => o,
        Err(e) => {
            api::error(w, e)?;
            return Ok(Next::Close);
        }
    };
    // `host-gateway` was parsed as the Mac's address; on a Linux host it's
    // the bridge gateway, as `docker run` gives (ctrs-init maps it there).
    let host = super::mirror::host_addr(engine);
    if host != super::ports::HOST_ADDR {
        let mac = format!("={}", super::ports::HOST_ADDR);
        for h in o.extra_hosts.iter_mut().filter(|h| h.ends_with(&mac)) {
            *h = format!("{}={host}", &h[..h.len() - mac.len()]);
        }
    }
    let _busy = Busy::new();
    let _reading = super::mirror::reading(&engine.store);
    http::begin_stream(w, 200, "application/json")?;
    let probe = w.try_clone()?;
    let began = Instant::now();
    let mut out = Out { w, broken: false };
    let result = run(req, engine, &mut o, r, &mut out, &probe);
    match result {
        Ok(images) => {
            let id = images[0].identity();
            let short: String = id.trim_start_matches("sha256:").chars().take(12).collect();
            if o.quiet {
                out.stream(&format!("{id}\n"));
            } else {
                out.line(json!({"aux": {"ID": id}}));
                out.stream(&format!("Successfully built {short}\n"));
            }
            for i in images.iter().filter(|i| !i.is_dangling()) {
                engine.emit_image("tag", i.identity(), &i.name);
                if !o.quiet {
                    out.stream(&format!("Successfully tagged {}\n", i.name));
                }
            }
            crate::diag::info!("image built", tags = o.tags.join(","), ms = began.elapsed().as_millis());
        }
        Err(m) => {
            crate::diag::warn!("build failed", error = m);
            match classic_failure(&m) {
                Some((m, code)) => out.line(json!({"errorDetail": {"code": code, "message": m}, "error": m})),
                None => out.line(json!({"errorDetail": {"message": m}, "error": m})),
            }
        }
    }
    if !out.broken {
        http::end(out.w)?;
    }
    // The body may be partly unread after a failure.
    Ok(Next::Close)
}

fn run(req: &Request, engine: &Engine, o: &mut Options, r: &mut dyn http::DynBufRead, out: &mut Out<'_>, probe: &UnixStream) -> Result<Vec<ctrs_image::Image>, String> {
    let quiet = o.quiet;
    // BuildKit writes to the VM's data disk, which waits for the Mac's space (CTRS-255).
    engine.check_mac_space().map_err(|e| e.to_string())?;
    let id = ensure_running(engine, &mut |m| {
        if !quiet {
            out.stream(&format!("{m}\n"));
        }
    })
    .map_err(|e| match e {
        Error::NotFound(m) | Error::Conflict(m) | Error::BadRequest(m) | Error::Unauthorized(m) | Error::Forbidden(m) | Error::Unavailable(m) | Error::Internal(m) => m,
        Error::Io(e) => e.to_string(),
    })?;
    let dir = format!("{WORK}/{}", super::engine::random_hex(8));
    run_ok(engine, &id, &["mkdir", "-p", &format!("{dir}/context")])?;
    let built = (|| {
        let env = match req.header("X-Registry-Config").and_then(registry_config) {
            Some(config) => {
                copy_in(engine, &id, &dir, &mut io::Cursor::new(tar(&[("docker/", None), ("docker/config.json", Some(&config))]))).map_err(|e| format!("{e:?}"))?;
                vec![format!("DOCKER_CONFIG={dir}/docker")]
            }
            None => Vec::new(),
        };
        if o.remote.is_none() {
            send_context(engine, &id, &dir, req, r, o)?;
        }
        // Push through the mirror when it listens: unchanged base
        // layers are already in the store, so only new blobs cross.
        let push = super::mirror::push_target(engine);
        let built = buildctl(engine, &id, &dir, o, env, out, probe, push.as_ref());
        if let (Err(_), Some(target)) = (&built, &push) {
            discard_pushed(engine, &target.repo);
        }
        built
    })();
    let _ = engine.exec_capture(&id, &["rm", "-rf", &dir]);
    built
}

/// The request body, unpacked into `dir/context` in the builder.
fn send_context(engine: &Engine, id: &str, dir: &str, req: &Request, r: &mut dyn http::DynBufRead, o: &mut Options) -> Result<(), String> {
    let mut body = http::Body::new(req, r);
    let mut head = Vec::with_capacity(512);
    (&mut body).take(512).read_to_end(&mut head).map_err(|e| format!("reading the build context: {e}"))?;
    let ctx = format!("{dir}/context");
    match sniff(&head) {
        // Two zero blocks after the body end an archive whose last entry
        // isn't padded (Compose's classic builder sends those).
        Context::Tar => copy_in(engine, id, &ctx, &mut io::Cursor::new(head).chain(body).chain(io::repeat(0).take(1024))).map_err(|e| format!("unpacking the build context: {e:?}")),
        Context::Compressed(flag) => {
            let argv: Vec<String> = ["tar", "-x", flag, "-f", "-", "-C", &ctx].map(str::to_owned).to_vec();
            match exec_with_input(engine, id, &argv, &mut io::Cursor::new(head).chain(body)) {
                Ok((0, _)) => Ok(()),
                Ok((_, m)) => Err(format!("unpacking the build context: {}", m.trim())),
                Err(e) => Err(format!("unpacking the build context: {e:?}")),
            }
        }
        Context::Zstd => Err("a zstd-compressed build context isn't supported: send it as tar, gzip, bzip2 or xz".into()),
        Context::Dockerfile => {
            let mut text = head;
            body.take(MAX_DOCKERFILE).read_to_end(&mut text).map_err(|e| format!("reading the Dockerfile: {e}"))?;
            o.dockerfile = "Dockerfile".into();
            copy_in(engine, id, &ctx, &mut io::Cursor::new(tar(&[("Dockerfile", Some(&text))]))).map_err(|e| format!("{e:?}"))
        }
    }
}

/// Runs the build: its progress (stderr) to the client as it comes, the
/// image archive (stdout) into ctrs's store as it comes.
#[allow(clippy::too_many_arguments)] // each argument is a distinct per-build input shared by callers
fn buildctl(engine: &Engine, id: &str, dir: &str, o: &Options, env: Vec<String>, out: &mut Out<'_>, probe: &UnixStream, push: Option<&super::mirror::PushTarget>) -> Result<Vec<ctrs_image::Image>, String> {
    let argv = o.argv(dir, push.map(|t| t.push_ref.as_str()));
    if !o.build_id.is_empty() {
        CANCELLABLE.lock().unwrap_or_else(|e| e.into_inner()).push((o.build_id.clone(), id.to_owned(), dir.to_owned()));
    }
    let built = buildctl_run(engine, id, dir, o, argv, env, out, probe, push.map(|t| t.repo.as_str()));
    CANCELLABLE.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, _, d)| d != dir);
    built
}

/// `POST /build/cancel?id=`: interrupts that build (BuildKit cancels on SIGINT).
pub fn cancel(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let id = req.query("id").unwrap_or_default();
    let found = CANCELLABLE.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(b, _, _)| !id.is_empty() && b == id).cloned();
    if let Some((_, container, dir)) = found {
        let _ = engine.exec_capture(&container, &["pkill", "-INT", "-f", &dir]);
    }
    Ok(Value::Null)
}

#[allow(clippy::too_many_arguments)]
fn buildctl_run(engine: &Engine, id: &str, dir: &str, o: &Options, argv: Vec<String>, env: Vec<String>, out: &mut Out<'_>, probe: &UnixStream, push_repo: Option<&str>) -> Result<Vec<ctrs_image::Image>, String> {
    let exec = engine.exec_create(id, internal_exec(&argv, false, env)).map_err(|e| format!("{e:?}"))?;
    let (_, rx) = engine.exec_start(&exec, Reader::Engine).map_err(|e| format!("{e:?}"))?;
    let mut cancelled = false;
    let mut tail: Vec<String> = Vec::new();
    let loaded = std::thread::scope(|s| {
        let (tx, lrx) = mpsc::sync_channel::<Vec<u8>>(64);
        // A push build sends no archive: stdout is empty and the mirror
        // already recorded the image, so there is nothing to load.
        let loader = if push_repo.is_some() {
            drop(lrx);
            None
        } else {
            Some(s.spawn(move || ctrs_image::archive::load(&engine.store, ChanReader { rx: lrx, buf: Vec::new(), at: 0 })))
        };
        let mut tx = loader.as_ref().map(|_| tx);
        let mut partial = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok((Stream::Stdout, data)) => {
                    // A loader that stopped (a bad archive) is reported below.
                    if tx.as_ref().is_some_and(|t| t.send(data).is_err()) {
                        tx = None;
                    }
                }
                Ok((Stream::Stderr, data)) => {
                    partial.extend_from_slice(&data);
                    while let Some(nl) = partial.iter().position(|b| *b == b'\n') {
                        let line = String::from_utf8_lossy(&partial[..=nl]).into_owned();
                        partial.drain(..=nl);
                        if !o.quiet {
                            out.stream(&line);
                        }
                        tail.push(line.trim_end().to_owned());
                        if tail.len() > 40 {
                            tail.remove(0);
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // `docker build` interrupted: BuildKit cancels on SIGINT.
            if !cancelled && (out.broken || super::ops::gone(probe)) {
                cancelled = true;
                out.broken = true;
                let _ = engine.exec_capture(id, &["pkill", "-INT", "-f", dir]);
            }
        }
        if !partial.is_empty() {
            let line = String::from_utf8_lossy(&partial).into_owned();
            if !o.quiet {
                out.stream(&format!("{line}\n"));
            }
            tail.push(line);
        }
        drop(tx);
        match loader {
            Some(l) => l.join().unwrap_or_else(|_| Err(io::Error::other("the image loader panicked"))),
            None => Ok(Vec::new()),
        }
    });
    let code = engine.with_exec(&exec, |e| e.exit_code.unwrap_or(-1)).unwrap_or(-1);
    engine.forget_exec(&exec);
    if cancelled {
        return Err("build cancelled".into());
    }
    if rx.cut() {
        return Err("BuildKit's output was cut short: the daemon fell too far behind reading it".into());
    }
    if code != 0 {
        return Err(failure(&tail, code));
    }
    if let Some(repo) = push_repo {
        return retag_pushed(engine, o, repo);
    }
    match loaded {
        Ok(images) if !images.is_empty() => Ok(images),
        Ok(_) => Err("BuildKit sent no image".into()),
        Err(e) => Err(format!("loading the built image into ctrs: {e}")),
    }
}

/// A push build's images sit in the store under the mirror's temp repo
/// names; give them the user's tags (or the config id, untagged) and
/// drop the temp records and unselected platform/attestation images. This
/// is the classic builder API, whose tags leave the images they held
/// dangling, as Docker's classic builder does.
fn retag_pushed(engine: &Engine, o: &Options, repo: &str) -> Result<Vec<ctrs_image::Image>, String> {
    retag_pushed_names(engine, &o.tags, repo, Previous::Dangles)
}

/// `retag_pushed` with the tag list spelled out: the h2c path learns
/// the tags from the SolveRequest's exporter attrs, not build Options.
/// Each image keeps the manifest and root digests BuildKit pushed it as,
/// which is how buildx names a docker-driver build's image, and the root
/// itself with every platform and attestation in it. The temporary records
/// go only once the kept ones name the root, which keeps their blobs.
/// `previous` says what becomes of an image a tag held.
pub(crate) fn retag_pushed_names(engine: &Engine, tags: &[String], repo: &str, previous: Previous) -> Result<Vec<ctrs_image::Image>, String> {
    let super::mirror::Pushed { keep, root: pushed_root, drop: mut temporary, lease: _held } = super::mirror::take_pushed(repo);
    let root = pushed_root.clone().filter(|r| engine.store.blob_path(r).is_ok_and(|p| p.is_file()));
    let mut out = Vec::new();
    for super::mirror::PushedImage { name, manifest } in keep {
        let Some(image) = engine.store.find(&name).map_err(|e| e.to_string())? else { continue };
        let tags: Vec<String> = if tags.is_empty() { vec![image.config_digest.clone()] } else { tags.to_vec() };
        for tag in tags {
            let mut tagged = image.tagged(tag);
            if !manifest.is_empty() {
                tagged.digest = manifest.clone();
                tagged.index_digest = pushed_root.clone().filter(|r| *r != manifest);
                tagged.root = root.clone();
            }
            engine.store.name_image(tagged.clone(), previous).map_err(|e| e.to_string())?;
            out.push(tagged);
        }
        temporary.push(name);
    }
    for name in &temporary {
        if out.iter().all(|i| i.name != *name) {
            engine.store.remove_image(name).map_err(|e| e.to_string())?;
        }
    }
    if out.is_empty() {
        Err("BuildKit pushed no image".into())
    } else {
        Ok(out)
    }
}

/// A solve that never reached its trailers pushed nothing usable:
/// drop the mirror's records and any partial images so the repo can
/// be reused cleanly, then the lease that held their blobs.
pub(crate) fn discard_pushed(engine: &Engine, repo: &str) {
    let super::mirror::Pushed { keep, drop, lease: _held, .. } = super::mirror::take_pushed(repo);
    for name in keep.into_iter().map(|k| k.name).chain(drop) {
        let _ = engine.store.remove_image(&name);
    }
}

/// A failed `RUN` in the classic builder's words, and its exit code, which
/// the CLI exits with: BuildKit says `process "<command>" did not complete
/// successfully: exit code: N`, quoting the command as Go's `%q` does.
fn classic_failure(m: &str) -> Option<(String, i64)> {
    let rest = m.split_once("process \"")?.1;
    let (quoted, code) = rest.rsplit_once("\" did not complete successfully: exit code: ")?;
    let code: i64 = code.trim().parse().ok()?;
    let command = go_unquote(quoted)?;
    Some((format!("The command '{command}' returned a non-zero code: {code}"), code))
}

/// The inside of a Go `%q` string.
fn go_unquote(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let hex = |chars: &mut std::str::Chars<'_>, n: usize| -> Option<u32> { u32::from_str_radix(&chars.by_ref().take(n).collect::<String>(), 16).ok() };
        out.push(match chars.next()? {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'a' => '\u{7}',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'v' => '\u{b}',
            'x' => char::from_u32(hex(&mut chars, 2)?)?,
            'u' => char::from_u32(hex(&mut chars, 4)?)?,
            'U' => char::from_u32(hex(&mut chars, 8)?)?,
            other => other,
        });
    }
    Some(out)
}

/// buildctl's own last word on a failed build (`error: failed to solve: …`).
fn failure(tail: &[String], code: i32) -> String {
    tail.iter()
        .rev()
        .find_map(|l| l.strip_prefix("error: ").or_else(|| l.strip_prefix("ERROR: ")))
        .map(str::to_owned)
        .or_else(|| tail.iter().rev().find(|l| !l.trim().is_empty()).cloned())
        .unwrap_or_else(|| format!("buildctl exited with code {code}"))
}

// --- Build cache -------------------------------------------------------------

/// `POST /build/prune`: BuildKit's prune, if the builder exists (started
/// for it if stopped). `{CachesDeleted, SpaceReclaimed}`, with Docker's
/// `null` when nothing was deleted.
pub fn prune(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let keep = PruneSpace::from_request(req)?;
    let (ids, space) = prune_cache(req, engine, &keep).map_err(|e| match e {
        Error::BadRequest(m) => Error::BadRequest(format!("failed to prune build cache: {m}")),
        Error::Io(e) => Error::Io(io::Error::new(e.kind(), format!("failed to prune build cache: {e}"))),
        other => other,
    })?;
    Ok(json!({"CachesDeleted": if ids.is_empty() { Value::Null } else { json!(ids) }, "SpaceReclaimed": space}))
}

/// The filters moby's builder accepts: `label` and `label!` are accepted
/// and change nothing, as there.
const PRUNE_FILTERS: [&str; 11] = ["until", "unused-for", "label", "label!", "id", "parent", "type", "description", "inuse", "shared", "private"];

/// A build-cache prune's space options, in bytes, as moby's handler reads
/// them: from API 1.48 `reserved-space` (`keep-storage` when that is 0),
/// `max-used-space` and `min-free-space`; before, `keep-storage` alone, as
/// the reserved space. buildctl's `--keep-storage-min`, `--keep-storage`
/// and `--free-storage` set the same three.
#[derive(Debug, Default, PartialEq, Eq)]
struct PruneSpace {
    reserved: i64,
    max_used: i64,
    min_free: i64,
}

impl PruneSpace {
    fn from_request(req: &Request) -> Result<PruneSpace, Error> {
        let bytes = |name: &str| -> Result<i64, Error> {
            let Some(v) = req.query(name).filter(|v| !v.is_empty()) else { return Ok(0) };
            v.parse::<i64>().map_err(|e| {
                let why = match e.kind() {
                    std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => "value out of range",
                    _ => "invalid syntax",
                };
                Error::BadRequest(format!("{name} is in bytes and expects an integer, got {v}: strconv.Atoi: parsing {}: {why}", Value::from(v)))
            })
        };
        if !req.api_at_least("1.48") {
            return Ok(PruneSpace { reserved: bytes("keep-storage")?, ..PruneSpace::default() });
        }
        let mut reserved = bytes("reserved-space")?;
        if reserved == 0 {
            reserved = bytes("keep-storage")?;
        }
        Ok(PruneSpace { reserved, max_used: bytes("max-used-space")?, min_free: bytes("min-free-space")? })
    }
}

fn prune_cache(req: &Request, engine: &Engine, keep: &PruneSpace) -> Result<(Vec<String>, u64), Error> {
    let f = api::filters(req, &PRUNE_FILTERS)?;
    let argv = prune_argv(req, &f, keep, SystemTime::now())?;
    if find(engine).is_none() {
        return Ok((Vec::new(), 0));
    }
    let _busy = Busy::new();
    let id = ensure_running(engine, &mut |_| {})?;
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let (code, text) = engine.exec_capture(&id, &argv)?;
    if code != 0 {
        let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("buildctl prune failed");
        return Err(Error::Io(io::Error::other(last.trim_start_matches("error: ").to_owned())));
    }
    Ok(parse_prune(&text))
}

fn prune_argv(req: &Request, f: &super::filters::Filters, keep: &PruneSpace, now: SystemTime) -> Result<Vec<String>, Error> {
    let mut a: Vec<String> = ["buildctl", "prune", "--format", "{{json .}}"].map(str::to_owned).to_vec();
    if req.flag("all") {
        a.push("--all".into());
    }
    // Docker's sizes are bytes; buildctl's are MB (10^6).
    for (bytes, flag) in [(keep.reserved, "--keep-storage-min"), (keep.max_used, "--keep-storage"), (keep.min_free, "--free-storage")] {
        if bytes > 0 {
            a.extend([flag.to_owned(), format!("{}", bytes as f64 / 1e6)]);
        }
    }
    let one = |key: &str| match f.values(key) {
        None => Ok(None),
        Some([v]) => Ok(Some(v.as_str())),
        Some(_) => Err(Error::BadRequest("filters expect only one value".into())),
    };
    let until = match (one("until")?, one("unused-for")?) {
        (Some(_), Some(_)) => return Err(Error::BadRequest(r#"conflicting filters: "until" and "unused-for""#.into())),
        (Some(v), None) => Some(("until", v)),
        (None, Some(v)) => Some(("unused-for", v)),
        (None, None) => None,
    };
    if let Some((key, v)) = until {
        let at = super::time::docker_time(v, now).map_err(|e| Error::BadRequest(format!("{key:?} filter expects a duration (e.g., '24h') or a timestamp: {e}")))?;
        let age = super::time::Timestamp::of(now).secs.saturating_sub(at.secs).max(0);
        a.extend(["--keep-duration".into(), format!("{age}s")]);
    }
    for (key, as_) in [("id", "id~="), ("parent", "parents=="), ("type", "type=="), ("description", "description==")] {
        if let Some(v) = one(key)? {
            a.extend(["--filter".into(), format!("{as_}{v}")]);
        }
    }
    for key in ["inuse", "shared", "private"] {
        one(key)?;
        if f.bool(key) == Some(true) || f.values(key).is_some_and(|v| v.iter().any(String::is_empty)) {
            a.extend(["--filter".into(), key.to_owned()]);
        }
    }
    Ok(a)
}

/// `buildctl prune --format '{{json .}}'`: one record per line.
fn parse_prune(text: &str) -> (Vec<String>, u64) {
    let mut ids = Vec::new();
    let mut space = 0;
    for v in text.lines().filter(|l| l.starts_with('{')).filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if let Some(id) = v["id"].as_str() {
            ids.push(id.to_owned());
        }
        space += v["size"].as_u64().unwrap_or(0);
    }
    (ids, space)
}

/// `system df`'s BuildCache: BuildKit's records while the builder runs
/// (asking a stopped one would start it); none otherwise.
pub fn cache(engine: &Engine) -> Value {
    let Some(snap) = find(engine) else { return json!([]) };
    if snap.status != Status::Running || classify(Some(&snap)) != Assessment::Matching {
        return json!([]);
    }
    let id = snap.id;
    let _busy = Busy::new();
    match engine.exec_capture(&id, &["buildctl", "du", "--format", "{{json .}}"]) {
        Ok((0, text)) => du_rows(&text),
        _ => json!([]),
    }
}

/// buildctl's usage records as Docker's BuildCache entries.
fn du_rows(text: &str) -> Value {
    let start = text.find('[').unwrap_or(text.len());
    let records: Vec<Value> = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Vec<Value>>().next().and_then(Result::ok).unwrap_or_default();
    Value::Array(
        records
            .iter()
            .map(|r| {
                json!({
                    "ID": r["id"], "Parent": r["parents"][0], "Parents": r["parents"], "Type": r["recordType"],
                    "Description": r["description"], "InUse": r["inUse"].as_bool().unwrap_or(false), "Shared": r["shared"].as_bool().unwrap_or(false),
                    "Size": r["size"].as_i64().unwrap_or(-1), "CreatedAt": r["createdAt"], "LastUsedAt": r["lastUsedAt"], "UsageCount": r["usageCount"].as_i64().unwrap_or(0),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stdin pump forwards what one read returns as one message to the
    /// guest, so the pair must hold a whole chunk while nobody reads it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_buildkit_pair_holds_a_stdin_chunk_unread_each_way() {
        fn unread_capacity(from: &UnixStream) -> usize {
            use std::io::Write as _;
            from.set_nonblocking(true).unwrap();
            let chunk = vec![0u8; 64 * 1024];
            let mut held = 0;
            loop {
                match (&mut &*from).write(&chunk) {
                    Ok(n) => held += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return held,
                    Err(e) => panic!("write: {e}"),
                }
            }
        }
        let (ours, theirs) = buildkit_pair().unwrap();
        assert!(unread_capacity(&ours) >= ctrs_proto::MAX_OUTPUT_CHUNK);
        assert!(unread_capacity(&theirs) >= ctrs_proto::MAX_OUTPUT_CHUNK);
    }

    fn snap(owned: bool, status: Status, paused: bool, image_id: &str) -> BuilderSnapshot {
        BuilderSnapshot {
            id: "abc123def456abc123def456abc123def456abc123def456abc123de".into(),
            name: container_name(),
            status,
            paused,
            image: if image_id == managed().config { PINNED.into() } else { IMAGE.into() },
            image_id: image_id.into(),
            owned,
            current_flags: true,
            created: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }
    }

    fn image_record(index: Option<&str>, manifest: &str, config: &str, platform: &str) -> ctrs_image::Image {
        ctrs_image::Image {
            name: PINNED.into(),
            digest: manifest.into(),
            index_digest: index.map(str::to_owned),
            config_digest: config.into(),
            layers: Vec::new(),
            size: 0,
            platform: platform.into(),
            created: String::new(),
            pulled_at: 0,
            config: ctrs_image::RunConfig::default(),
            root: None,
        }
    }

    #[test]
    fn assessment_matrix() {
        let m = managed();
        #[cfg(target_arch = "x86_64")]
        assert_eq!(m.os_arch, "linux/amd64");
        #[cfg(target_arch = "aarch64")]
        assert_eq!(m.os_arch, "linux/arm64");

        assert_eq!(classify(None), Assessment::Fresh);
        assert_eq!(classify(Some(&snap(true, Status::Running, false, m.config))), Assessment::Matching);
        assert_eq!(classify(Some(&snap(true, Status::Exited, false, m.config))), Assessment::Matching);
        assert_eq!(classify(Some(&snap(true, Status::Running, true, m.config))), Assessment::Matching);
        let listening_on_tcp = |status| BuilderSnapshot { current_flags: false, ..snap(true, status, false, m.config) };
        assert_eq!(classify(Some(&listening_on_tcp(Status::Exited))), Assessment::StaleStopped);
        assert_eq!(classify(Some(&listening_on_tcp(Status::Running))), Assessment::StaleRunning);

        let stale = format!("sha256:{}", "0".repeat(64));
        assert_eq!(classify(Some(&snap(true, Status::Created, false, &stale))), Assessment::StaleStopped);
        assert_eq!(classify(Some(&snap(true, Status::Exited, false, &stale))), Assessment::StaleStopped);
        assert_eq!(classify(Some(&snap(true, Status::Running, false, &stale))), Assessment::StaleRunning);
        assert_eq!(classify(Some(&snap(true, Status::Running, true, &stale))), Assessment::StalePaused);

        assert_eq!(classify(Some(&snap(false, Status::Running, false, m.config))), Assessment::Foreign);
        assert_eq!(classify(Some(&snap(false, Status::Exited, false, &stale))), Assessment::Foreign);
    }

    #[test]
    fn versions_come_from_the_verified_image_id() {
        assert_eq!(buildkit_version_of(IDENTITY_AMD64.config), "v0.35.0");
        assert_eq!(buildkit_version_of(IDENTITY_ARM64.config), "v0.35.0");
        assert_eq!(buildkit_version_of(&format!("sha256:{}", "f".repeat(64))), "unknown");
        assert_eq!(emulator_version_of(IDENTITY_AMD64.config), "QEMU 10.2.3");
        assert_eq!(emulator_version_of(IDENTITY_ARM64.config), "QEMU 10.2.3");
        assert_eq!(emulator_version_of(&format!("sha256:{}", "f".repeat(64))), "unknown");
    }

    #[test]
    fn pin_records_must_match_the_whole_triple() {
        let m = managed();
        let good = image_record(Some(m.index), m.manifest, m.config, m.os_arch);
        assert!(verify_pin_record(&good).is_ok());

        let wrong_index = image_record(Some(&format!("sha256:{}", "1".repeat(64))), m.manifest, m.config, m.os_arch);
        assert!(verify_pin_record(&wrong_index).is_err());
        let missing_index = image_record(None, m.manifest, m.config, m.os_arch);
        assert!(verify_pin_record(&missing_index).is_err());
        let wrong_manifest = image_record(Some(m.index), &format!("sha256:{}", "2".repeat(64)), m.config, m.os_arch);
        assert!(verify_pin_record(&wrong_manifest).is_err());
        let wrong_config = image_record(Some(m.index), m.manifest, &format!("sha256:{}", "3".repeat(64)), m.os_arch);
        assert!(verify_pin_record(&wrong_config).is_err());
        let wrong_platform = image_record(Some(m.index), m.manifest, m.config, "linux/arm");
        assert!(verify_pin_record(&wrong_platform).is_err());
    }

    #[test]
    fn buildkitd_identity_is_the_frozen_candidate() {
        assert_eq!(PINNED_VERSION, "v0.35.0");
        assert_eq!(IDENTITY_AMD64.index, IDENTITY_ARM64.index);
        assert!(PINNED.contains(IDENTITY_AMD64.index));
    }

    /// BuildKit looks the emulator up by name and skips it when it isn't
    /// executable, so the file taking its place must be a plain 0644 file.
    #[test]
    fn hidden_amd64_emulator_is_not_executable() {
        let archive = tar(&[(AMD64_QEMU, Some(&[]))]);
        assert_eq!(&archive[..AMD64_QEMU.len() + 1], format!("{AMD64_QEMU}\0").as_bytes());
        assert_eq!(&archive[100..108], b"0000644\0");
        assert_eq!(archive[156], b'0');
        assert_eq!(&archive[124..136], b"00000000000\0");
    }

    #[test]
    fn emulator_probe_reports_each_fault() {
        let ok = parse_emulator_probe("ok\n", "buildx_buildkit_ctrs-build0");
        assert_eq!(ok["status"], "ok");
        let absent = parse_emulator_probe("missing\n", "buildx_buildkit_ctrs-build0");
        assert_eq!(absent["status"], "absent");
        assert!(absent["reason"].as_str().unwrap().contains("missing"));
        assert!(absent["remediation"].as_str().unwrap().contains("buildx_buildkit_ctrs-build0"));
        let nonexec = parse_emulator_probe("nonexec\n", "buildx_buildkit_ctrs-build0");
        assert_eq!(nonexec["status"], "absent");
        let corrupt = parse_emulator_probe("corrupt\n", "buildx_buildkit_ctrs-build0");
        assert_eq!(corrupt["status"], "unusable");
        assert!(corrupt["remediation"].as_str().unwrap().contains("re-provisions"));
        let unprobed = parse_emulator_probe("garbage\n", "buildx_buildkit_ctrs-build0");
        assert_eq!(unprobed["status"], "unknown");
        let empty = parse_emulator_probe("", "buildx_buildkit_ctrs-build0");
        assert_eq!(empty["status"], "unknown");
    }

    fn req(query: &[(&str, &str)]) -> Request {
        Request::internal("POST", "/build", query, Vec::new())
    }

    #[test]
    fn mirror_build_keeps_buildkit_layer_compression() {
        let options = Options::parse(&req(&[("t", "app")])).unwrap();
        let args = options.argv("/tmp/ctrs-build/x", Some("mirror.local/push/build:latest"));
        let output = args.windows(2).find(|pair| pair[0] == "--output").unwrap();
        assert_eq!(output[1], "type=image,\"name=mirror.local/push/build:latest\",push=true");
    }

    #[test]
    fn reads_the_build_query() {
        let o = Options::parse(&req(&[
            ("t", "app"),
            ("t", "ghcr.io/o/app:1"),
            ("dockerfile", "./docker/Dockerfile.dev"),
            ("buildargs", r#"{"B":"2","A":"1","UNSET":null}"#),
            ("labels", r#"{"team":"core"}"#),
            ("nocache", "1"),
            ("pull", "1"),
            ("q", "1"),
            ("platform", "linux/AMD64"),
            ("networkmode", "host"),
            ("extrahosts", "db:10.0.0.2"),
            ("extrahosts", "host.docker.internal:host-gateway"),
            ("shmsize", "67108864"),
            ("cachefrom", r#"["ghcr.io/o/app:cache"]"#),
            ("ulimits", r#"[{"Name":"nofile","Soft":1024,"Hard":2048}]"#),
            ("target", "dev"),
            ("rm", "1"),
            ("forcerm", "0"),
        ]))
        .unwrap();
        assert_eq!(o.tags, ["app:latest", "ghcr.io/o/app:1"]);
        assert_eq!(o.dockerfile, "docker/Dockerfile.dev");
        assert_eq!(o.build_args, [("A".to_owned(), "1".to_owned()), ("B".to_owned(), "2".to_owned())]);
        assert!(o.no_cache && o.pull && o.quiet);
        assert_eq!(o.platform, "linux/amd64");
        assert_eq!(o.extra_hosts, ["db=10.0.0.2".to_owned(), format!("host.docker.internal={}", super::super::ports::HOST_ADDR)]);
        let a = o.argv("/tmp/ctrs-build/x", None);
        let has = |pair: &[&str]| a.windows(pair.len()).any(|w| w == pair);
        assert!(has(&["--opt", "filename=Dockerfile.dev"]));
        assert!(has(&["--local", "context=/tmp/ctrs-build/x/context", "--local", "dockerfile=/tmp/ctrs-build/x/context/docker"]));
        assert!(has(&["--opt", "build-arg:A=1"]) && has(&["--opt", "label:team=core"]) && has(&["--opt", "target=dev"]));
        assert!(has(&["--opt", "image-resolve-mode=pull"]) && has(&["--no-cache"]) && has(&["--opt", "platform=linux/amd64"]));
        assert!(has(&["--opt", "force-network-mode=host"]) && has(&["--allow", "network.host"]));
        assert!(has(&["--opt", "shm-size=67108864"]) && has(&["--opt", "ulimit=nofile=1024:2048"]));
        assert!(has(&["--import-cache", "type=registry,ref=ghcr.io/o/app:cache"]));
        assert_eq!(a.last().unwrap(), "type=docker,\"name=app:latest,ghcr.io/o/app:1\",dest=-");
        assert!(!a.iter().any(|x| x.contains("UNSET")));
    }

    #[test]
    fn plain_build_and_refusals() {
        // Platform normalization for the classic build, matching buildx.
        let v8 = Options::parse(&req(&[("platform", "linux/arm64/v8")])).unwrap();
        assert_eq!(v8.platform, "linux/arm64");
        assert!(Options::parse(&req(&[("platform", "banana")])).is_err());
        assert!(Options::parse(&req(&[("platform", "linux/arm/v7")])).is_err());
        assert!(Options::parse(&req(&[("platform", "windows/amd64")])).is_err());
        assert!(Options::parse(&req(&[("platform", "linux/arm64/v9")])).is_err());
        assert!(Options::parse(&req(&[("platform", "linux/amd64/")])).is_err());
        assert!(Options::parse(&req(&[("platform", "linux//arm64")])).is_err());
        let o = Options::parse(&req(&[])).unwrap();
        assert_eq!(o.dockerfile, "Dockerfile");
        let a = o.argv("/d", None);
        assert!(a.windows(2).any(|w| w == ["--local", "dockerfile=/d/context"]));
        assert_eq!(a.last().unwrap(), "type=docker,dest=-");
        assert!(Options::parse(&req(&[("t", "Bad:Tag!")])).is_err());
        assert!(Options::parse(&req(&[("dockerfile", "../Dockerfile")])).is_err());
        assert!(Options::parse(&req(&[("networkmode", "mynet")])).is_err());
        assert!(Options::parse(&req(&[("version", "2")])).is_err());
        let remote = Options::parse(&req(&[("remote", "https://github.com/o/r.git#main")])).unwrap().argv("/d", None);
        assert!(remote.windows(2).any(|w| w == ["--opt", "context=https://github.com/o/r.git#main"]));
        assert!(!remote.iter().any(|x| x == "--local"));
    }

    #[test]
    fn sniffs_the_context() {
        let t = tar(&[("Dockerfile", Some(b"FROM alpine\n"))]);
        assert_eq!(sniff(&t[..512]), Context::Tar);
        assert_eq!(sniff(&[0x1f, 0x8b, 8]), Context::Compressed("-z"));
        assert_eq!(sniff(b"BZh91AY"), Context::Compressed("-j"));
        assert_eq!(sniff(&[0xfd, b'7', b'z', b'X', b'Z', 0]), Context::Compressed("-J"));
        assert_eq!(sniff(b"FROM alpine\nRUN true\n"), Context::Dockerfile);
        assert_eq!(sniff(b""), Context::Tar);
        // The archive reads back with the tar crate (as the guest's would).
        let mut a = ::tar::Archive::new(io::Cursor::new(t));
        let mut e = a.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(e.path().unwrap().to_str(), Some("Dockerfile"));
        let mut s = String::new();
        e.read_to_string(&mut s).unwrap();
        assert_eq!(s, "FROM alpine\n");
    }

    #[test]
    fn registry_config_becomes_docker_config() {
        let header = ctrs_image::b64::encode(br#"{"https://index.docker.io/v1/":{"username":"u","password":"p"},"ghcr.io":{"identitytoken":"tok"},"empty":{}}"#);
        let v: Value = serde_json::from_slice(&registry_config(&header).unwrap()).unwrap();
        assert_eq!(v["auths"]["https://index.docker.io/v1/"]["auth"], ctrs_image::b64::encode(b"u:p"));
        assert_eq!(v["auths"]["ghcr.io"]["identitytoken"], "tok");
        assert!(v["auths"].get("empty").is_none());
    }

    #[test]
    fn prune_and_du() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let argv = |filters: &str| {
            let r = Request::internal("POST", "/build/prune", &[("all", "1"), ("keep-storage", "5000000000"), ("filters", filters)], Vec::new());
            let f = api::filters(&r, &PRUNE_FILTERS)?;
            prune_argv(&r, &f, &PruneSpace::from_request(&r)?, now)
        };
        let a = argv(r#"{"until":["24h"],"type":["regular"],"label":["keep"],"label!":["a=b"]}"#).unwrap();
        let has = |pair: &[&str]| a.windows(pair.len()).any(|w| w == pair);
        assert!(has(&["--all"]) && has(&["--keep-storage-min", "5000"]) && has(&["--keep-duration", "86400s"]) && has(&["--filter", "type==regular"]), "keep-storage is moby's reserved space: {a:?}");
        assert!(!a.iter().any(|x| x.contains("keep") && x != "--keep-storage-min" && x != "--keep-duration"), "{a:?}");
        let space = |api: &str, q: &[(&str, &str)]| PruneSpace::from_request(&Request::internal("POST", "/build/prune", q, Vec::new()).at_api(api));
        let all = [("keep-storage", "1"), ("reserved-space", "2"), ("max-used-space", "3"), ("min-free-space", "4")];
        assert_eq!(space("1.47", &all).unwrap(), PruneSpace { reserved: 1, max_used: 0, min_free: 0 }, "before API 1.48 only keep-storage");
        assert_eq!(space("1.48", &all).unwrap(), PruneSpace { reserved: 2, max_used: 3, min_free: 4 }, "reserved-space over keep-storage");
        assert_eq!(space("1.48", &[("keep-storage", "1"), ("reserved-space", "0")]).unwrap().reserved, 1, "keep-storage when reserved-space is 0");
        assert!(matches!(space("1.47", &[("reserved-space", "x")]), Ok(PruneSpace { reserved: 0, .. })), "a later option is not read before 1.48");
        match space("1.48", &[("max-used-space", "5MB")]) {
            Err(Error::BadRequest(m)) => assert_eq!(m, r#"max-used-space is in bytes and expects an integer, got 5MB: strconv.Atoi: parsing "5MB": invalid syntax"#),
            other => panic!("{other:?}"),
        }
        let a = argv(r#"{"until":["2026-01-15T08:00:00Z"]}"#).unwrap();
        assert!(a.windows(2).any(|w| w == ["--keep-duration", "31536000s"]), "{a:?}");
        let refused = |filters: &str| match argv(filters) {
            Err(Error::BadRequest(m)) => m,
            other => panic!("{filters}: {other:?}"),
        };
        assert_eq!(refused(r#"{"id":["a","b"]}"#), "filters expect only one value");
        assert_eq!(refused(r#"{"until":["1h"],"unused-for":["2h"]}"#), r#"conflicting filters: "until" and "unused-for""#);
        assert_eq!(refused(r#"{"until":["bad"]}"#), r#""until" filter expects a duration (e.g., '24h') or a timestamp: failed to parse value as time or duration: invalid seconds "bad": invalid syntax"#);
        assert_eq!(refused(r#"{"mutable":["true"]}"#), "invalid filter 'mutable'");
        let (ids, space) = parse_prune("{\"id\":\"a\",\"size\":10}\n{\"id\":\"b\",\"size\":5}\n");
        assert_eq!((ids, space), (vec!["a".to_owned(), "b".to_owned()], 15));
        let rows = du_rows(r#"[{"id":"x","mutable":false,"inUse":true,"size":42,"parents":["p"],"createdAt":"2026-10-30T10:00:00Z","lastUsedAt":null,"usageCount":3,"description":"mount / from exec","recordType":"regular","shared":true}]"#);
        assert_eq!(rows, json!([{
            "ID": "x", "Parent": "p", "Parents": ["p"], "Type": "regular",
            "Size": 42, "InUse": true, "Shared": true, "UsageCount": 3,
            "Description": "mount / from exec", "CreatedAt": "2026-10-30T10:00:00Z", "LastUsedAt": null,
        }]));
        let rows = du_rows(r#"[{"id":"empty","size":0},{"id":"unknown","size":-1},{"id":"missing"}]"#);
        assert_eq!(rows[0]["Size"], 0);
        assert_eq!(rows[1]["Size"], -1);
        assert_eq!(rows[2]["Size"], -1);
    }

    #[test]
    fn readiness_proof_tracks_the_live_incarnation() {
        let started = UNIX_EPOCH + Duration::from_secs(100);
        let valid = |id, pid, time, status, paused, vm_stopped| fingerprint(id, pid, time, status, paused, vm_stopped, 0);
        let original = valid("id", 42, Some(started), Status::Running, false, false);
        let mut proof = None;
        retain_proof(&mut proof, original.clone(), original.clone(), true);
        assert!(reuse(&mut proof, original.clone()));
        for changed in [
            valid("other", 42, Some(started), Status::Running, false, false),
            valid("id", 43, Some(started), Status::Running, false, false),
            valid("id", 42, Some(started + Duration::from_nanos(1)), Status::Running, false, false),
            valid("id", 42, Some(started), Status::Running, true, false),
            valid("id", 42, Some(started), Status::Exited, false, false),
            valid("id", 42, Some(started), Status::Running, false, true),
            valid("id", 0, Some(started), Status::Running, false, false),
            valid("id", 42, None, Status::Running, false, false),
            valid("", 42, Some(started), Status::Running, false, false),
            valid("id", 42, Some(UNIX_EPOCH), Status::Running, false, false),
            fingerprint("id", 42, Some(started), Status::Running, false, false, 1),
            None,
        ] {
            let mut proof = original.clone();
            assert!(!reuse(&mut proof, changed));
            assert!(proof.is_none());
        }
        let mut proof = original.clone();
        retain_proof(&mut proof, original.clone(), original.clone(), false);
        assert!(!reuse(&mut proof, original.clone()));
        retain_proof(&mut proof, original.clone(), valid("id", 43, Some(started), Status::Running, false, false), true);
        assert!(!reuse(&mut proof, original.clone()));
        retain_proof(&mut proof, original.clone(), None, true);
        assert!(!reuse(&mut proof, original));
        retain_proof(&mut proof, None, None, true);
        assert!(proof.is_none());
    }

    #[test]
    fn idle_decision_rechecks_last_use_after_ensure() {
        assert!(idle_expired(500, 100, 300));
        assert!(!idle_expired(500, 499, 300));
        assert!(!idle_expired(500, 0, 300));
        assert!(!idle_expired(500, 100, 0));
    }

    #[test]
    fn cache_cap_and_config() {
        assert_eq!(default_cache(0), 20 * GB);
        assert_eq!(default_cache(100 * GB), 10 * GB);
        assert_eq!(default_cache(2000 * GB), 20 * GB);
        assert!(config_toml(8 * GB, "").contains(&format!("maxUsedSpace = {}", 8 * GB)));
        assert_eq!(failure(&["#5 ERROR: boom".into(), "error: failed to solve: boom".into()], 1), "failed to solve: boom");
        let run = |m: &str| classic_failure(m);
        assert_eq!(run(r#"failed to solve: process "/bin/sh -c exit 3" did not complete successfully: exit code: 3"#), Some(("The command '/bin/sh -c exit 3' returned a non-zero code: 3".into(), 3)));
        assert_eq!(
            run(r#"failed to solve: process "/bin/sh -c echo \"a b\" \\ x" did not complete successfully: exit code: 127"#),
            Some((r#"The command '/bin/sh -c echo "a b" \ x' returned a non-zero code: 127"#.into(), 127))
        );
        assert_eq!(run("failed to solve: failed to read dockerfile: open Dockerfile: no such file or directory"), None);
        assert_eq!(failure(&[], 2), "buildctl exited with code 2");
    }
}
