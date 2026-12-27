//! ctrs's images as a registry, for its BuildKit: `FROM myapp:dev` (an
//! image built or loaded here, never pushed) works as it does with Docker.
//!
//! A read-only registry API on 127.0.0.1, which containers reach at
//! host.docker.internal. buildkitd.toml names it as a mirror of every
//! registry ctrs has images from; a mirror that answers 404 is skipped, so
//! anything not here comes from the registry itself. Paths carry a secret
//! (`/v2/<token>/<registry>/<repo>/…`), so other local users can't read
//! images through it. An image kept with its root is served as the store
//! keeps it: the root, and each manifest it lists that is here, so a pull's
//! other platforms come from the registry. Other images get a manifest made
//! from their record (layers, config), the same bytes every time.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::{Value, json};

use ctrs_image::{Image, Reference};

use super::engine::Engine;

/// Tried first, so a builder started by buildx after a daemon restart still
/// finds the mirror its config names.
const PORT: u16 = 47_391;

static LISTENING: OnceLock<Option<u16>> = OnceLock::new();

static PUSH_UPLOADS: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();

fn uploads() -> &'static Mutex<HashMap<String, PathBuf>> {
    PUSH_UPLOADS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// What one build's pushes to its mirror repo left, from the moment it
/// starts pushing until it has named its result or failed:
/// the lease that holds the blobs its BuildKit finds here or uploads, each
/// manifest PUT under the repo by its digest, the digest each tag was last
/// PUT as, the platform manifest an index PUT under a ref selects, and the
/// images its manifests made, which reach the store only under the names the
/// build gives them. A `sha256:` GET answers only for the
/// repo that received the PUT, so an identical rebuild's manifest does not
/// look already pushed and BuildKit sends the PUT that names its result.
struct BuildPush {
    lease: ctrs_image::Lease,
    manifests: HashMap<String, Vec<u8>>,
    tags: HashMap<String, String>,
    picks: HashMap<String, String>,
    images: Vec<PushedImage>,
}

static PUSHES: OnceLock<Mutex<HashMap<String, BuildPush>>> = OnceLock::new();

fn pushes() -> std::sync::MutexGuard<'static, HashMap<String, BuildPush>> {
    PUSHES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the push of a build to `repo`, with its lease.
fn lease_push(store: &ctrs_image::Store, repo: &str) {
    let push = BuildPush { lease: store.lease(), manifests: HashMap::new(), tags: HashMap::new(), picks: HashMap::new(), images: Vec::new() };
    pushes().insert(repo.to_owned(), push);
}

/// `f` with the push of the build pushing to `repo`; None when no build is.
fn with_push<T>(repo: &str, f: impl FnOnce(&mut BuildPush) -> T) -> Option<T> {
    pushes().get_mut(repo).map(f)
}

/// `f` with the lease of the build pushing to `repo`; None when no build is.
fn under_lease<T>(repo: &str, f: impl FnOnce(&ctrs_image::Lease) -> T) -> Option<T> {
    with_push(repo, |p| f(&p.lease))
}

/// Whether a build pushing to `repo` will find `digest` here, as a blob
/// HEAD answers it: held for that build if one is.
fn pushed_blob_present(store: &ctrs_image::Store, repo: &str, digest: &str) -> bool {
    under_lease(repo, |l| l.has(digest)).unwrap_or_else(|| store.blob_path(digest).is_ok_and(|p| p.is_file()))
}

/// [`pushed_blob_present`] with the size the manifest gives.
fn pushed_blob_has(store: &ctrs_image::Store, repo: &str, digest: &str, size: u64) -> bool {
    under_lease(repo, |l| l.has_blob(digest, size)).unwrap_or_else(|| store.has_blob(digest, size))
}

/// A writer for a blob a build uploads to `repo`, held for it.
fn pushed_blob_writer(repo: &str, digest: &str) -> io::Result<ctrs_image::BlobWriter> {
    under_lease(repo, |l| l.blob_writer(digest)).unwrap_or_else(|| Err(no_push(repo)))
}

/// The mirror's secret path segment, kept in the state directory so it
/// survives restarts (the builder's config keeps naming it).
fn token() -> String {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN
        .get_or_init(|| {
            let path = super::state_dir().ok().map(|d| d.join("build-mirror-token"));
            if let Some(t) = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| t.trim().to_owned()).filter(|t| t.len() == 32) {
                return t;
            }
            let t = super::engine::random_hex(16);
            if let Some(p) = path {
                let _ = save_token(&p, &t);
            }
            t
        })
        .clone()
}

/// Writes the token readable by its owner only from the moment the file
/// exists: written and then chmod-ed, it was the umask's 0644 in between,
/// and other local users could read it there.
fn save_token(path: &std::path::Path, token: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    // One already there (not a valid token) is replaced, mode and all.
    let _ = std::fs::remove_file(path);
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(token.as_bytes())
}

/// Starts the server (at the daemon's start: a listening socket costs
/// nothing while no build asks).
pub fn start(engine: &Arc<Engine>) {
    LISTENING.get_or_init(|| {
        let wanted = PORT;
        let listener = TcpListener::bind(("127.0.0.1", wanted)).or_else(|_| TcpListener::bind(("127.0.0.1", 0))).ok()?;
        let port = listener.local_addr().ok()?.port();
        let me = Arc::downgrade(engine);
        // On a Linux host the builder reaches the mirror at the default
        // bridge's gateway (mirror_host): containers have no way to the
        // host's loopback there, so it listens on that address too.
        #[cfg(target_os = "linux")]
        if let Some(gateway) = bridge_gateway(&engine.lock_net()) {
            match bind_freely(gateway, port) {
                Ok(l) => {
                    let me = me.clone();
                    let _ = std::thread::Builder::new().name("ctrs-build-mirror".into()).spawn(move || serve(l, me));
                }
                Err(e) => crate::diag::warn!("image mirror not on the bridge; builds pull from registries", error = e),
            }
        }
        std::thread::Builder::new().name("ctrs-build-mirror".into()).spawn(move || serve(listener, me)).ok()?;
        crate::diag::info!("image mirror for builds", port = port);
        Some(port)
    });
    // Upload temp files cannot outlive the process that owned them.
    sweep_uploads(engine, None);
}

/// Removes `tmp/upload.*` files: all of them at start (the upload table
/// is in-memory, so none can still be live), or only ones older than
/// `max_age` that no upload owns, on the next upload request.
fn sweep_uploads(engine: &Engine, max_age: Option<Duration>) {
    let live = uploads().lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(engine.store.root().join("tmp")) else { return };
    for e in rd.flatten() {
        let is_upload = e.file_name().to_str().is_some_and(|n| n.starts_with("upload."));
        if !is_upload || live.values().any(|p| *p == e.path()) {
            continue;
        }
        if let Some(max) = max_age {
            let fresh = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|d| d <= max);
            if fresh {
                continue;
            }
        }
        let _ = std::fs::remove_file(e.path());
    }
}

/// buildkitd.toml lines: this mirror for every registry ctrs has images
/// from (Docker Hub always), over plain HTTP.
#[cfg(target_os = "linux")]
fn mirror_host(networks: &super::network::Networks) -> String {
    bridge_gateway(networks).map_or_else(|| super::ports::HOST_ADDR.into(), super::network::ip_str)
}

/// The default bridge's gateway, which containers reach the host at.
#[cfg(target_os = "linux")]
fn bridge_gateway(networks: &super::network::Networks) -> Option<[u8; 4]> {
    networks.find("bridge").map(|n| n.gateway).filter(|g| *g != [0; 4])
}

/// A listener on `ip:port` before the address exists: the bridge (and
/// its gateway address) is made with the first container (IP_FREEBIND).
#[cfg(target_os = "linux")]
fn bind_freely(ip: [u8; 4], port: u16) -> io::Result<TcpListener> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: plain socket creation; owned at once.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is fresh and ours.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let one: libc::c_int = 1;
    for opt in [(libc::SOL_SOCKET, libc::SO_REUSEADDR), (libc::IPPROTO_IP, libc::IP_FREEBIND)] {
        // SAFETY: setsockopt with an int of the stated size on a socket we own.
        if unsafe { libc::setsockopt(fd, opt.0, opt.1, (&one as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: sockaddr_in is plain data; all-zero is valid, then filled in.
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = port.to_be();
    sin.sin_addr.s_addr = u32::from_ne_bytes(ip);
    // SAFETY: bind and listen on our socket with a sockaddr_in of its size.
    unsafe {
        if libc::bind(fd, (&sin as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t) != 0 || libc::listen(fd, 128) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(TcpListener::from(sock))
}

#[cfg(not(target_os = "linux"))]
fn mirror_host(_networks: &super::network::Networks) -> String {
    super::ports::HOST_ADDR.into()
}

/// The port the mirror listens on, once started.
pub fn port() -> Option<u16> {
    LISTENING.get().copied().flatten()
}

/// A unique build repo for one `docker build`: pushes land under
/// `/v2/<token>/push/<repo>/…` and are retagged when the build ends.
/// `None` when the mirror isn't listening (the caller falls back to
/// streaming the image archive).
fn push_repo() -> Option<String> {
    port().map(|_| format!("b{}", super::engine::random_hex(4)))
}

/// The full image reference buildkit pushes to for `repo`: the token
/// leads the repo path so requests land under `/v2/<token>/push/…`.
pub fn push_ref(engine: &Engine, repo: &str) -> Option<String> {
    Some(format!("{}:{}/{}/push/{}", host_addr(engine), port()?, token(), repo))
}

/// What a build's pushes to one mirror repo left: the images to keep, the
/// digest of the root the tag named (an index, or the kept image's
/// manifest), and the lease that holds their blobs meanwhile.
#[derive(Debug)]
pub struct Pushed {
    pub keep: Vec<PushedImage>,
    pub root: Option<String>,
    pub lease: Option<ctrs_image::Lease>,
}

/// An image a push made, named after the push repo and ref, and the
/// manifest it was pushed as.
#[derive(Debug)]
pub struct PushedImage {
    pub image: Image,
    pub manifest: String,
}

/// Where one build's image push goes: the mirror repo and the full
/// reference BuildKit pushes to.
#[derive(Debug)]
pub struct PushTarget {
    pub repo: String,
    pub push_ref: String,
}

/// A fresh push target for one stored export, with its lease; `None` when
/// the mirror isn't listening. [`take_pushed`] ends the lease.
pub fn push_target(engine: &Engine) -> Option<PushTarget> {
    let repo = push_repo()?;
    let push_ref = push_ref(engine, &repo)?;
    lease_push(&engine.store, &repo);
    Some(PushTarget { repo, push_ref })
}

/// Forgets everything pushes to `repo` recorded, and hands over the lease
/// that holds their blobs, to drop once the images to keep have names.
pub fn take_pushed(repo: &str) -> Pushed {
    let Some(push) = pushes().remove(repo) else { return Pushed { keep: Vec::new(), root: None, lease: None } };
    let pick = push.picks.get("latest");
    let root = push.tags.get("latest").cloned();
    crate::diag::debug!("take_pushed", repo = repo, names = format!("{:?}", push.images.iter().map(|i| &i.image.name).collect::<Vec<_>>()), pick = format!("{pick:?}"), root = format!("{root:?}"));
    let keep = push.images.into_iter().filter(|i| pick.is_none_or(|p| *p == i.manifest)).collect();
    Pushed { keep, root, lease: Some(push.lease) }
}

/// Where a build reaches this computer: the address `--add-host
/// x:host-gateway` gets, the one the mirror is reached at. On a Linux host
/// (and Windows' engine in WSL2) that's the default bridge's gateway, as
/// for `docker run`; 198.19.248.254 only leads anywhere in the Mac's VM.
pub fn host_addr(engine: &Engine) -> String {
    mirror_host(&engine.lock_net())
}

pub fn config(engine: &Engine) -> String {
    let Some(port) = LISTENING.get().copied().flatten() else { return String::new() };
    let host = format!("{}:{port}", mirror_host(&engine.lock_net()));
    let mut registries = vec!["docker.io".to_owned()];
    for i in engine.store.images().unwrap_or_default() {
        if let Ok(r) = Reference::parse(&i.name)
            && !registries.contains(&r.registry)
            && !ctrs_image::reference::is_local(&r.registry)
        {
            registries.push(r.registry);
        }
    }
    let token = token();
    let mut out = String::new();
    for r in registries {
        out.push_str(&format!("[registry.\"{r}\"]\n  mirrors = [\"{host}/{token}/{r}\"]\n"));
    }
    out.push_str(&format!("[registry.\"{host}\"]\n  http = true\n"));
    out
}

fn serve(listener: TcpListener, engine: Weak<Engine>) {
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let Some(engine) = engine.upgrade() else { return };
        let _ = std::thread::Builder::new().name("ctrs-build-mirror".into()).spawn(move || {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = answer(conn, &engine);
        });
    }
}

/// One request, then the connection closes.
fn answer(conn: TcpStream, engine: &Engine) -> io::Result<()> {
    // Bodies (blob uploads) are unbounded, so the reader is not capped;
// the header block is bounded by count instead.
    let mut r = BufReader::with_capacity(64 << 10, &conn);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if headers.len() > 100 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many headers"));
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let mut w = &conn;
    let head = |w: &mut &TcpStream, status: &str, extra: &str, len: u64| write!(w, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {len}\r\n{extra}\r\n");
    // `/v2/<token>/push/<repo>/…`: a build's image push. Blobs are
    // content-addressed, so a HEAD that finds one ends its upload.
    if let Some(push) = parse_push(target.split('?').next().unwrap_or_default(), &token()) {
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or_default();
        return push_answer(&mut r, engine, &method, push, query, header("content-length").and_then(|v| v.parse().ok()), header("transfer-encoding").is_some_and(|v| v.contains("chunked")), &mut w);
    }
    if method != "GET" && method != "HEAD" {
        return head(&mut w, "405 Method Not Allowed", "", 0);
    }
    match lookup(&engine.store, target.split('?').next().unwrap_or_default(), &token()) {
        Some(Found::Manifest { bytes, digest, media_type }) => {
            head(&mut w, "200 OK", &format!("Content-Type: {media_type}\r\nDocker-Content-Digest: {digest}\r\n"), bytes.len() as u64)?;
            if method == "GET" {
                w.write_all(&bytes)?;
            }
        }
        Some(Found::Blob(path, digest)) => {
            let mut f = std::fs::File::open(&path)?;
            let len = f.metadata()?.len();
            head(&mut w, "200 OK", &format!("Content-Type: application/octet-stream\r\nDocker-Content-Digest: {digest}\r\n"), len)?;
            if method == "GET" {
                io::copy(&mut f, &mut w)?;
            }
        }
        None => head(&mut w, "404 Not Found", "", 0)?,
    }
    w.flush()
}

/// A push path: `/v2/<token>/push/<repo>/blobs/<digest>`,
/// `…/blobs/uploads[/<uuid>]`, or `…/manifests/<ref>`.
#[derive(Debug, PartialEq, Eq)]
enum Push {
    Blob(String, String),
    UploadNew(String),
    Upload(String, String),
    Manifest(String, String),
}

fn parse_push(path: &str, token: &str) -> Option<Push> {
    let rest = path.strip_prefix("/v2/")?.strip_prefix(token)?.strip_prefix("/push/")?;
    if let Some(repo) = rest.strip_suffix("/blobs/uploads/").or_else(|| rest.strip_suffix("/blobs/uploads")) {
        return Some(Push::UploadNew(repo.to_owned()));
    }
    if let Some((repo, uuid)) = rest.split_once("/blobs/uploads/")
        && !uuid.is_empty()
        && !uuid.contains('/')
    {
        return Some(Push::Upload(repo.to_owned(), uuid.to_owned()));
    }
    if let Some((repo, digest)) = rest.rsplit_once("/blobs/")
        && !repo.is_empty()
        && !digest.is_empty()
        && !digest.contains('/')
    {
        return Some(Push::Blob(repo.to_owned(), digest.to_owned()));
    }
    if let Some((repo, reference)) = rest.rsplit_once("/manifests/")
        && !repo.is_empty()
        && !reference.is_empty()
        && !reference.contains('/')
    {
        return Some(Push::Manifest(repo.to_owned(), reference.to_owned()));
    }
    None
}

const MAX_MANIFEST: u64 = 8 << 20;
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
/// The media type of an attestation manifest's layers.
const IN_TOTO: &str = "application/vnd.in-toto+json";

/// The body as a reader of exactly its bytes (content-length or
/// chunked), for `r` positioned just past the headers.
enum Body<'a, 'b> {
    Len { r: &'a mut BufReader<&'b TcpStream>, left: u64 },
    Chunked { r: &'a mut BufReader<&'b TcpStream>, line: String, left: u64 },
    Empty,
}

impl Read for Body<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Body::Len { r, left } => {
                if *left == 0 {
                    return Ok(0);
                }
                let want = (*left).min(buf.len() as u64) as usize;
                let n = r.read(&mut buf[..want])?;
                *left -= n as u64;
                Ok(n)
            }
            Body::Chunked { r, line, left } => {
                if *left == 0 {
                    // Next chunk header.
                    line.clear();
                    if r.read_line(line)? == 0 {
                        return Ok(0);
                    }
                    let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))? as u64;
                    if size == 0 {
                        // Trailer headers, then the empty line.
                        loop {
                            line.clear();
                            if r.read_line(line)? == 0 || line.trim().is_empty() {
                                return Ok(0);
                            }
                        }
                    }
                    *left = size;
                }
                let want = (*left).min(buf.len() as u64) as usize;
                let n = r.read(&mut buf[..want])?;
                *left -= n as u64;
                if *left == 0 {
                    // The CRLF after each chunk's data.
                    let mut crlf = [0u8; 2];
                    r.read_exact(&mut crlf)?;
                }
                Ok(n)
            }
            Body::Empty => Ok(0),
        }
    }
}

fn body<'a, 'b>(r: &'a mut BufReader<&'b TcpStream>, len: Option<u64>, chunked: bool) -> Body<'a, 'b> {
    if chunked {
        Body::Chunked { r, line: String::new(), left: 0 }
    } else if let Some(n) = len.filter(|n| *n > 0) {
        Body::Len { r, left: n }
    } else {
        Body::Empty
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        if k != key {
            return None;
        }
        // `sha256:` arrives as `sha256%3A`; blob digests need the colon back.
        let bytes = v.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len()
                && let Ok(b) = u8::from_str_radix(&v[i + 1..i + 3], 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8(out).ok()
    })
}

/// `/v2/<token>/push/…` requests: the OCI distribution push protocol,
/// writing blobs into the store under their digest and recording
/// manifests as images the build's caller retags.
fn push_answer(r: &mut BufReader<&TcpStream>, engine: &Engine, method: &str, push: Push, query: &str, len: Option<u64>, chunked: bool, w: &mut &TcpStream) -> io::Result<()> {
    let head = |w: &mut &TcpStream, status: &str, extra: &str, len: u64| write!(w, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {len}\r\n{extra}\r\n");
    match push {
        Push::Blob(repo, digest) => {
            if method == "HEAD" || method == "GET" {
                // Content-addressed: presence is the whole answer, whoever
                // pushed it first. Only size is unknown, so any file counts.
                // A 200 makes BuildKit skip the upload, so the build holds it.
                let exists = pushed_blob_present(&engine.store, &repo, &digest);
                if exists {
                    let size = engine.store.blob_path(&digest).ok().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
                    head(w, "200 OK", &format!("Content-Type: application/octet-stream\r\nDocker-Content-Digest: {digest}\r\n"), size)?;
                    if method == "GET"
                        && let Ok(path) = engine.store.blob_path(&digest) {
                            io::copy(&mut std::fs::File::open(path)?, w)?;
                        }
                } else {
                    head(w, "404 Not Found", "", 0)?;
                }
            } else {
                head(w, "405 Method Not Allowed", "", 0)?;
            }
        }
        Push::UploadNew(repo) => {
            if method != "POST" {
                return head(w, "405 Method Not Allowed", "", 0);
            }
            // Monolithic POST (?digest= with the blob as the body) or a
            // mount request (?mount=, which we never satisfy: 202 starts
            // a normal upload either way).
            if let Some(digest) = query_param(query, "digest") {
                let mut ingest = match pushed_blob_writer(&repo, &digest) {
                    Ok(w) => w,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return head(w, "404 Not Found", "", 0),
                    Err(e) => return Err(e),
                };
                io::copy(&mut body(r, len, chunked), &mut ingest)?;
                let written = ingest.finish()?;
                head(w, "201 Created", &format!("Location: /v2/x/blobs/{digest}\r\nDocker-Content-Digest: {digest}\r\n"), 0)?;
                let _ = written;
                let _ = repo;
                return w.flush();
            }
            // A dropped connection leaks its upload file; ten idle minutes
            // is far past any live PATCH, so sweep those before adding one.
            sweep_uploads(engine, Some(Duration::from_secs(600)));
            let uuid = super::engine::random_hex(8);
            let path = engine.store.root().join("tmp").join(format!("upload.{uuid}"));
            std::fs::File::create(&path)?;
            uploads().lock().unwrap_or_else(|e| e.into_inner()).insert(uuid.clone(), path);
            let loc = format!("/v2/{}/push/{repo}/blobs/uploads/{uuid}", token());
            head(w, "202 Accepted", &format!("Location: {loc}\r\nDocker-Upload-UUID: {uuid}\r\nRange: 0-0\r\n"), 0)?;
        }
        Push::Upload(repo, uuid) => {
            let path = uploads().lock().unwrap_or_else(|e| e.into_inner()).get(&uuid).cloned();
            let Some(path) = path else {
                return head(w, "404 Not Found", "", 0);
            };
            match method {
                "PATCH" => {
                    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
                    io::copy(&mut body(r, len, chunked), &mut f)?;
                    let size = f.metadata()?.len();
                    head(w, "202 Accepted", &format!("Location: /v2/{}/push/{repo}/blobs/uploads/{uuid}\r\nDocker-Upload-UUID: {uuid}\r\nRange: 0-{size}\r\n", token()), 0)?;
                }
                "PUT" => {
                    let Some(digest) = query_param(query, "digest") else {
                        return head(w, "400 Bad Request", "", 0);
                    };
                    {
                        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
                        io::copy(&mut body(r, len, chunked), &mut f)?;
                    }
                    let mut ingest = match pushed_blob_writer(&repo, &digest) {
                        Ok(w) => w,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return head(w, "404 Not Found", "", 0),
                        Err(e) => return Err(e),
                    };
                    io::copy(&mut std::fs::File::open(&path)?, &mut ingest)?;
                    ingest.finish()?;
                    uploads().lock().unwrap_or_else(|e| e.into_inner()).remove(&uuid);
                    let _ = std::fs::remove_file(&path);
                    head(w, "201 Created", &format!("Location: /v2/x/blobs/{digest}\r\nDocker-Content-Digest: {digest}\r\n"), 0)?;
                }
                _ => return head(w, "405 Method Not Allowed", "", 0),
            }
        }
        Push::Manifest(repo, reference) => match method {
            "GET" | "HEAD" => {
                // Serve what this build pushed: ref → manifest digest →
                // bytes. Anything else is not there.
                let bytes = with_push(&repo, |p| p.manifest(&reference).cloned()).flatten();
                match bytes {
                    Some(b) => {
                        let d = ctrs_image::store::sha256_digest(&b);
                        head(w, "200 OK", &format!("Content-Type: application/vnd.oci.image.manifest.v1+json\r\nDocker-Content-Digest: {d}\r\n"), b.len() as u64)?;
                        if method == "GET" {
                            w.write_all(&b)?;
                        }
                    }
                    None => head(w, "404 Not Found", "", 0)?,
                }
            }
            "PUT" => {
                let mut bytes = Vec::new();
                body(r, len, chunked).take(MAX_MANIFEST).read_to_end(&mut bytes)?;
                let digest = match put_manifest(engine, &repo, &reference, bytes) {
                    Ok(digest) => digest,
                    Err(e) => {
                        // A registry answers a bad manifest with a status,
                        // not a dropped connection: buildkitd retries PUTs
                        // on EOF and an unanswerable conn turns one bad
                        // manifest into a failed push.
                        let msg = format!("{{\"errors\":[{{\"code\":\"BLOB_UNKNOWN\",\"message\":\"{}\"}}]}}", e.to_string().replace('"', "'"));
                        head(w, "400 Bad Request", "Content-Type: application/json\r\n", msg.len() as u64)?;
                        w.write_all(msg.as_bytes())?;
                        return w.flush();
                    }
                };
                head(w, "201 Created", &format!("Docker-Content-Digest: {digest}\r\n"), 0)?;
            }
            _ => return head(w, "405 Method Not Allowed", "", 0),
        },
    }
    w.flush()
}

impl BuildPush {
    /// The manifest `reference` names among the ones PUT here: by digest,
    /// or the one its tag was last PUT as.
    fn manifest(&self, reference: &str) -> Option<&Vec<u8>> {
        if reference.starts_with("sha256:") {
            return self.manifests.get(reference);
        }
        self.manifests.get(self.tags.get(reference)?)
    }
}

/// A manifest PUT under `repo` as `reference`: recorded, then answered
/// by its digest and, for a tag, by the tag. Returns its digest.
fn put_manifest(engine: &Engine, repo: &str, reference: &str, bytes: Vec<u8>) -> io::Result<String> {
    record_manifest(engine, repo, reference, &bytes)?;
    let digest = ctrs_image::store::sha256_digest(&bytes);
    with_push(repo, |p| {
        if !reference.starts_with("sha256:") {
            p.tags.insert(reference.to_owned(), digest.clone());
        }
        p.manifests.insert(digest.clone(), bytes);
    })
    .ok_or_else(|| no_push(repo))?;
    Ok(digest)
}

fn no_push(repo: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no build is pushing to {repo}"))
}

/// A pushed manifest, kept in the store as a blob so the image keeps the
/// root it came in, every platform and attestation: an image index resolves
/// to its selected platform manifest; an image manifest becomes an image
/// of this push, which the build names when it ends, unless it holds
/// attestations.
fn record_manifest(engine: &Engine, repo: &str, reference: &str, bytes: &[u8]) -> io::Result<()> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("manifest: {e}")))?;
    let digest = ctrs_image::store::sha256_digest(bytes);
    crate::diag::debug!("mirror manifest PUT", repo = repo, reference = reference, digest = digest.clone(), index = v["manifests"].is_array());
    if !under_lease(repo, |l| l.has(&digest)).ok_or_else(|| no_push(repo))? {
        let mut blob = pushed_blob_writer(repo, &digest)?;
        blob.write_all(bytes)?;
        blob.finish()?;
    }
    if let Some(entries) = v["manifests"].as_array() {
        // An index (or manifest list): pick the entry for this host's
        // platform, skipping attestation manifests, and remember the
        // choice for `repo:ref`.
        let host = ctrs_image::Platform::host_linux();
        let pick = entries
            .iter()
            .filter(|m| m["annotations"]["vnd.docker.reference.type"].as_str() != Some("attestation-manifest"))
            .find(|m| {
                let p = &m["platform"];
                p["os"].as_str() == Some(host.os.as_str()) && p["architecture"].as_str() == Some(host.architecture.as_str())
            })
            .or_else(|| entries.iter().find(|m| m["annotations"]["vnd.docker.reference.type"].as_str() != Some("attestation-manifest")));
        if let Some(d) = pick.and_then(|m| m["digest"].as_str()) {
            with_push(repo, |p| p.picks.insert(reference.to_owned(), d.to_owned())).ok_or_else(|| no_push(repo))?;
        }
        return Ok(());
    }
    // An image manifest: config + layers, already pushed as blobs.
    let config_digest = v["config"]["digest"].as_str().unwrap_or_default().to_owned();
    let mut layers = Vec::new();
    for l in v["layers"].as_array().into_iter().flatten() {
        layers.push(ctrs_image::Layer {
            digest: l["digest"].as_str().unwrap_or_default().to_owned(),
            size: l["size"].as_u64().unwrap_or(0),
            media_type: l["mediaType"].as_str().unwrap_or_default().to_owned(),
        });
    }
    // Attestation manifests hold in-toto statements, not filesystem layers,
    // and artifacts have no image's config. A `FROM scratch` build that adds
    // no files is an image without a layer.
    const IMAGE_CONFIGS: [&str; 2] = ["application/vnd.oci.image.config.v1+json", "application/vnd.docker.container.image.v1+json"];
    let is_image = if layers.is_empty() { IMAGE_CONFIGS.iter().any(|t| v["config"]["mediaType"] == **t) } else { layers.iter().any(|l| l.media_type != IN_TOTO) };
    if !is_image {
        crate::diag::debug!("mirror manifest skipped", repo = repo, reference = reference, reason = "not an image");
        return Ok(());
    }
    // A registry refuses a manifest whose blobs it does not have
    // (BLOB_UNKNOWN); recording one anyway would leave an image whose
    // layers can never deploy. Concurrent pushes share blob uploads
    // inside buildkitd, so a manifest can legitimately arrive while a
    // sibling push's identical blob is still committing — wait briefly
    // for presence (commits are atomic renames, so presence is proof)
    // before refusing.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let config_ready = pushed_blob_present(&engine.store, repo, &config_digest);
        let missing = layers.iter().find(|l| !pushed_blob_has(&engine.store, repo, &l.digest, l.size));
        if config_ready && missing.is_none() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let what = match missing {
                Some(l) => format!("missing blob {}", l.digest),
                None => format!("missing config blob {config_digest}"),
            };
            crate::diag::debug!("mirror manifest skipped", repo = repo, reference = reference, reason = what.clone());
            return Err(io::Error::new(io::ErrorKind::InvalidData, what));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let config_bytes = engine.store.read_config(&config_digest)?;
    let config: Value = serde_json::from_slice(&config_bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("image config: {e}")))?;
    // Digest refs name the image `m<hex>`; tag refs keep the tag.
    let name = if reference.starts_with("sha256:") {
        format!("{repo}:m{}", digest.get(7..23).unwrap_or(&digest))
    } else {
        format!("{repo}:{reference}")
    };
    let image = ctrs_image::archive::from_config(name.clone(), &config_digest, &config, layers)?;
    with_push(repo, |p| {
        p.images.retain(|i| i.image.name != name);
        p.images.push(PushedImage { image, manifest: digest });
    })
    .ok_or_else(|| no_push(repo))
}

#[derive(Debug)]
enum Found {
    Manifest { bytes: Vec<u8>, digest: String, media_type: String },
    Blob(std::path::PathBuf, String),
}

/// An image's manifest as ctrs serves it, and its digest.
fn manifest(store: &ctrs_image::Store, i: &Image) -> Option<(Vec<u8>, String)> {
    let config_size = std::fs::metadata(store.blob_path(&i.config_digest).ok()?).ok()?.len();
    let m = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": i.config_digest, "size": config_size},
        "layers": i.layers.iter().map(|l| json!({"mediaType": l.media_type, "digest": l.digest, "size": l.size})).collect::<Vec<Value>>(),
    });
    let bytes = serde_json::to_vec(&m).ok()?;
    let digest = ctrs_image::store::sha256_digest(&bytes);
    Some((bytes, digest))
}

/// `/v2/<token>/<registry>/<repo…>/manifests/<tag|digest>` or `…/blobs/<digest>`.
fn parse(path: &str, token: &str) -> Option<(String, String, bool, String)> {
    let rest = path.strip_prefix("/v2/")?.strip_prefix(token)?.strip_prefix('/')?;
    let (registry, rest) = rest.split_once('/')?;
    let (repo, kind, reference) = if let Some((repo, r)) = rest.rsplit_once("/manifests/") {
        (repo, true, r)
    } else {
        let (repo, r) = rest.rsplit_once("/blobs/")?;
        (repo, false, r)
    };
    (!repo.is_empty() && !reference.is_empty() && !reference.contains('/')).then(|| (registry.to_owned(), repo.to_owned(), kind, reference.to_owned()))
}

/// What the mirror path names, found among the images here or among what
/// the mirror has shown a build that still runs, and from then on held for
/// every build that runs now.
fn lookup(store: &ctrs_image::Store, path: &str, token: &str) -> Option<Found> {
    let (registry, repo, is_manifest, reference) = parse(path, token)?;
    let shown_in = format!("{registry}/{repo}");
    let found = find(store, &registry, &repo, is_manifest, &reference).or_else(|| shown_before(store, &shown_in, is_manifest, &reference))?;
    show(&shown_in, &found);
    Some(found)
}

fn find(store: &ctrs_image::Store, registry: &str, repo: &str, is_manifest: bool, reference: &str) -> Option<Found> {
    let images = store.images().ok()?;
    let in_repo = |i: &&Image| Reference::parse(&i.name).is_ok_and(|n| n.registry == registry && n.repository == repo);
    let made = |i: &Image| manifest(store, i).map(|(bytes, digest)| Found::Manifest { bytes, digest, media_type: OCI_MANIFEST.to_owned() });
    let kept = |i: &Image, digest: &str| i.root.as_deref().and_then(|root| store.root_manifest(root, digest)).map(|(bytes, media_type)| Found::Manifest { bytes, digest: digest.to_owned(), media_type });
    if is_manifest {
        if reference.starts_with("sha256:") {
            return images.iter().filter(in_repo).find_map(|i| kept(i, reference).or_else(|| made(i).filter(|f| matches!(f, Found::Manifest { digest, .. } if digest == reference))));
        }
        let wanted = Reference::parse(&format!("{registry}/{repo}:{reference}")).ok()?.short();
        let i = images.iter().find(|i| i.name == wanted)?;
        return i.root.as_deref().and_then(|root| kept(i, root)).or_else(|| made(i));
    }
    // Only blobs of that repository's images.
    let owned = images.iter().filter(in_repo).any(|i| store.blobs_of(i).contains(reference));
    let path = store.blob_path(reference).ok()?;
    (owned && path.is_file()).then(|| Found::Blob(path, reference.to_owned()))
}

/// A digest the mirror showed a running build under `shown_in`, which it
/// still has though no image here names it any more.
fn shown_before(store: &ctrs_image::Store, shown_in: &str, is_manifest: bool, reference: &str) -> Option<Found> {
    if !readers().values().any(|r| r.shown.contains(&(shown_in.to_owned(), reference.to_owned()))) {
        return None;
    }
    let path = store.blob_path(reference).ok()?;
    if !is_manifest {
        return path.is_file().then(|| Found::Blob(path, reference.to_owned()));
    }
    let bytes = std::fs::read(&path).ok()?;
    let m: Value = serde_json::from_slice(&bytes).ok()?;
    let media_type = m["mediaType"].as_str().unwrap_or(if m["manifests"].is_array() { OCI_INDEX } else { OCI_MANIFEST }).to_owned();
    Some(Found::Manifest { bytes, digest: reference.to_owned(), media_type })
}

/// One build that may fetch from the mirror, and what the mirror has
/// shown while it runs: BuildKit resolves a FROM's manifest and config
/// when a build starts and fetches its layers when a step needs them, so
/// each blob a build was shown stays, held by its lease, and is still
/// served under the repository it was shown in, while another build
/// replaces the image.
struct Reader {
    lease: ctrs_image::Lease,
    shown: std::collections::HashSet<(String, String)>,
}

static READERS: OnceLock<Mutex<HashMap<u64, Reader>>> = OnceLock::new();
static NEXT_READER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn readers() -> std::sync::MutexGuard<'static, HashMap<u64, Reader>> {
    READERS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner())
}

/// A build in progress, for what the mirror shows it: dropped when the
/// build ends, which frees what no other build was shown.
#[must_use]
pub struct Reading(u64);

/// Starts holding what the mirror shows from now on for a build.
pub fn reading(store: &ctrs_image::Store) -> Reading {
    let id = NEXT_READER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    readers().insert(id, Reader { lease: store.lease(), shown: std::collections::HashSet::new() });
    Reading(id)
}

impl Drop for Reading {
    fn drop(&mut self) {
        let ended = readers().remove(&self.0);
        drop(ended);
    }
}

/// Holds what `found` names for every build that runs now: a blob, or a
/// manifest with the config, layers and manifests it lists.
fn show(shown_in: &str, found: &Found) {
    let digests: Vec<String> = match found {
        Found::Blob(_, digest) => vec![digest.clone()],
        Found::Manifest { bytes, digest, .. } => {
            let m: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
            let named = std::iter::once(&m["config"]).chain(m["layers"].as_array().into_iter().flatten()).chain(m["manifests"].as_array().into_iter().flatten());
            std::iter::once(digest.clone()).chain(named.filter_map(|d| d["digest"].as_str().map(str::to_owned))).collect()
        }
    };
    for reader in readers().values_mut() {
        for d in &digests {
            reader.lease.hold(d);
            reader.shown.insert((shown_in.to_owned(), d.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mirror_paths() {
        assert_eq!(parse("/v2/tok/docker.io/library/myapp/manifests/dev", "tok"), Some(("docker.io".into(), "library/myapp".into(), true, "dev".into())));
        assert_eq!(parse("/v2/tok/ghcr.io/o/r/blobs/sha256:ab", "tok"), Some(("ghcr.io".into(), "o/r".into(), false, "sha256:ab".into())));
        assert_eq!(parse("/v2/wrong/docker.io/library/a/manifests/x", "tok"), None);
        assert_eq!(parse("/v2/tok/docker.io/manifests/x", "tok"), None);
        assert_eq!(parse("/v2/", "tok"), None);
    }

    #[test]
    fn parses_push_paths() {
        assert_eq!(parse_push("/v2/tok/push/b1/blobs/uploads", "tok"), Some(Push::UploadNew("b1".into())));
        assert_eq!(parse_push("/v2/tok/push/b1/blobs/uploads/", "tok"), Some(Push::UploadNew("b1".into())));
        assert_eq!(parse_push("/v2/tok/push/b1/blobs/uploads/abc", "tok"), Some(Push::Upload("b1".into(), "abc".into())));
        assert_eq!(parse_push("/v2/tok/push/b1/blobs/sha256:ff", "tok"), Some(Push::Blob("b1".into(), "sha256:ff".into())));
        assert_eq!(parse_push("/v2/tok/push/b1/manifests/latest", "tok"), Some(Push::Manifest("b1".into(), "latest".into())));
        assert_eq!(parse_push("/v2/tok/push/b1/manifests/sha256:aa", "tok"), Some(Push::Manifest("b1".into(), "sha256:aa".into())));
        assert_eq!(parse_push("/v2/wrong/push/b1/manifests/x", "tok"), None);
        assert_eq!(parse_push("/v2/tok/docker.io/library/a/manifests/x", "tok"), None);
    }

    #[test]
    fn query_params_are_percent_decoded() {
        assert_eq!(query_param("digest=sha256%3Aab%2Fcd&mount=x", "digest").as_deref(), Some("sha256:ab/cd"));
        assert_eq!(query_param("mount=sha256%3Aaa", "digest"), None);
        assert_eq!(query_param("digest=plain", "digest").as_deref(), Some("plain"));
    }

    #[test]
    fn a_pulled_index_is_served_whole_and_its_absent_platforms_fall_through() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-root-{}", std::process::id()));
        let store = ctrs_image::Store::open(&dir).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (config, config_size) = put(br#"{"os":"linux","architecture":"arm64","config":{}}"#);
        let (layer, layer_size) = put(b"layer-arm64");
        let layer_type = "application/vnd.oci.image.layer.v1.tar+gzip";
        let arm = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config, "size": config_size},
            "layers": [{"mediaType": layer_type, "digest": layer, "size": layer_size}]})).unwrap();
        let (arm_digest, arm_size) = put(&arm);
        let amd_digest = format!("sha256:{}", "a".repeat(64));
        let index_type = "application/vnd.oci.image.index.v1+json";
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": index_type, "manifests": [
            {"mediaType": OCI_MANIFEST, "digest": amd_digest, "size": 500, "platform": {"os": "linux", "architecture": "amd64"}},
            {"mediaType": OCI_MANIFEST, "digest": arm_digest, "size": arm_size, "platform": {"os": "linux", "architecture": "arm64"}}]})).unwrap();
        let (index_digest, _) = put(&index);
        let layers = vec![ctrs_image::Layer { digest: layer.clone(), size: layer_size, media_type: layer_type.into() }];
        store.put_image(Image { name: "alpine:3.22".into(), digest: arm_digest.clone(), index_digest: Some(index_digest.clone()), config_digest: config.clone(), layers, size: layer_size,
            platform: "linux/arm64".into(), created: String::new(), pulled_at: 0, config: Default::default(), root: Some(index_digest.clone()) }).unwrap();
        let get = |repo: &str, what: &str| lookup(&store, &format!("/v2/tok/docker.io/library/{repo}/{what}"), "tok");

        let served = |found: Option<Found>| match found {
            Some(Found::Manifest { bytes, digest, media_type }) => Some((ctrs_image::store::sha256_digest(&bytes), digest, media_type)),
            _ => None,
        };
        assert_eq!(served(get("alpine", "manifests/3.22")), Some((index_digest.clone(), index_digest.clone(), index_type.to_owned())), "the tag answers the index the pull kept");
        assert_eq!(served(get("alpine", &format!("manifests/{index_digest}"))), Some((index_digest.clone(), index_digest.clone(), index_type.to_owned())));
        assert_eq!(served(get("alpine", &format!("manifests/{arm_digest}"))), Some((arm_digest.clone(), arm_digest.clone(), OCI_MANIFEST.to_owned())), "the pulled platform is here");
        assert!(get("alpine", &format!("manifests/{amd_digest}")).is_none(), "a platform never pulled comes from the registry");
        assert!(matches!(get("alpine", &format!("blobs/{layer}")), Some(Found::Blob(_, d)) if d == layer));
        assert!(get("other", &format!("manifests/{arm_digest}")).is_none(), "only the repository's own images");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_blob_a_build_found_here_survives_the_image_it_came_from_being_dropped() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-lease-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let store = &engine.store;
        let image = |name: &str, config: &str, layers: Vec<ctrs_image::Layer>| Image {
            name: name.into(),
            digest: config.into(),
            index_digest: None,
            config_digest: config.into(),
            size: layers.iter().map(|l| l.size).sum(),
            layers,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: None,
        };
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let layer_type = "application/vnd.oci.image.layer.v1.tar+gzip";
        let (shared, shared_size) = put(b"the base layer");
        let base = ctrs_image::Layer { digest: shared.clone(), size: shared_size, media_type: layer_type.into() };
        let (old_config, _) = put(br#"{"os":"linux","architecture":"arm64","config":{},"comment":"old"}"#);
        store.put_image(image("app:v1", &old_config, vec![base.clone()])).unwrap();
        let (other_config, _) = put(br#"{"os":"linux","architecture":"arm64","config":{},"comment":"other"}"#);
        let other = image("app:v1", &other_config, Vec::new());
        drop(fixture);
        let present = |d: &str| store.blob_path(d).unwrap().is_file();

        let repo = format!("b{}", super::super::engine::random_hex(4));
        lease_push(store, &repo);
        assert!(pushed_blob_present(store, &repo, &shared), "HEAD answers 200, so BuildKit does not upload it");
        let config = br#"{"os":"linux","architecture":"arm64","config":{},"comment":"new"}"#;
        let new_config = ctrs_image::store::sha256_digest(config);
        let mut w = pushed_blob_writer(&repo, &new_config).unwrap();
        w.write_all(config).unwrap();
        w.finish().unwrap();

        store.name_image(other, ctrs_image::store::Previous::Forgotten).unwrap();
        assert!(!present(&old_config), "a rebuild elsewhere dropped the image the build found the layer in");
        assert!(present(&shared), "and the build still holds that layer");

        let manifest = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": new_config, "size": config.len()},
            "layers": [{"mediaType": layer_type, "digest": shared, "size": shared_size}]})).unwrap();
        record_manifest(&engine, &repo, "latest", &manifest).unwrap();
        let built = super::super::builder::retag_pushed_names(&engine, &["app:v2".to_owned()], &repo, ctrs_image::store::Previous::Forgotten).unwrap();
        assert_eq!(built[0].layers, vec![base]);
        assert!(present(&shared) && present(&new_config), "the built image keeps them");
        assert!(store.find(&format!("{repo}:latest")).unwrap().is_none(), "under the names it was given and no other");
        assert!(pushed_blob_writer(&repo, &new_config).is_err(), "and the build's lease is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `FROM scratch` with nothing but metadata: BuildKit's manifest lists no
    /// layers, was taken for no image, and the build ended without one.
    #[test]
    fn a_build_without_a_layer_is_an_image_and_an_artifact_is_none() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-no-layer-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let config = br#"{"os":"linux","architecture":"arm64","config":{"Cmd":["/x"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        let digest = ctrs_image::store::sha256_digest(config);
        let push = |config_type: &str| {
            let repo = format!("b{}", super::super::engine::random_hex(4));
            lease_push(&engine.store, &repo);
            let mut w = pushed_blob_writer(&repo, &digest).unwrap();
            w.write_all(config).unwrap();
            w.finish().unwrap();
            let manifest = json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": {"mediaType": config_type, "digest": digest, "size": config.len()}, "layers": []});
            record_manifest(&engine, &repo, "latest", manifest.to_string().as_bytes()).unwrap();
            super::super::builder::retag_pushed_names(&engine, &["empty:1".to_owned()], &repo, ctrs_image::store::Previous::Forgotten)
        };
        assert_eq!(push("application/vnd.oci.empty.v1+json").unwrap_err(), "BuildKit pushed no image");
        for config_type in ["application/vnd.oci.image.config.v1+json", "application/vnd.docker.container.image.v1+json"] {
            let built = push(config_type).unwrap();
            assert_eq!((built[0].name.as_str(), built[0].layers.len()), ("empty:1", 0));
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_the_mirror_showed_a_build_stays_until_the_build_ends() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-shown-{}", super::super::engine::random_hex(8)));
        let store = ctrs_image::Store::open(&dir).unwrap();
        let fixture = store.lease();
        let put = |bytes: &[u8]| {
            let mut w = fixture.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let (config, _) = put(br#"{"os":"linux","architecture":"arm64","config":{},"comment":"v1"}"#);
        let (layer, layer_size) = put(b"the layer of v1");
        let (other, _) = put(br#"{"os":"linux","architecture":"arm64","config":{},"comment":"v2"}"#);
        let image = |config: &str, layers: Vec<ctrs_image::Layer>| Image {
            name: "app:dev".into(),
            digest: config.into(),
            index_digest: None,
            config_digest: config.into(),
            size: layers.iter().map(|l| l.size).sum(),
            layers,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: None,
        };
        store.put_image(image(&config, vec![ctrs_image::Layer { digest: layer.clone(), size: layer_size, media_type: "application/vnd.oci.image.layer.v1.tar".into() }])).unwrap();
        drop(fixture);
        let get = |repo: &str, what: &str| lookup(&store, &format!("/v2/tok/docker.io/library/{repo}/{what}"), "tok");
        let present = |d: &str| store.blob_path(d).unwrap().is_file();

        let build = reading(&store);
        assert!(matches!(get("app", "manifests/dev"), Some(Found::Manifest { .. })), "the build resolves its FROM");
        store.name_image(image(&other, Vec::new()), ctrs_image::store::Previous::Forgotten).unwrap();
        assert!(present(&layer) && present(&config), "another build replaced the image, and the first still holds what it was shown");
        assert!(matches!(get("app", &format!("blobs/{layer}")), Some(Found::Blob(_, d)) if d == layer), "and fetches the layer when a step needs it");
        assert!(get("other", &format!("blobs/{layer}")).is_none(), "only under the repository it was shown in");
        drop(build);
        assert!(!present(&layer) && !present(&config), "the build ended, and nothing keeps them");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn remembers(repo: &str) -> bool {
        pushes().contains_key(repo)
    }

    #[test]
    fn a_build_that_named_its_result_leaves_nothing_of_its_push_behind() {
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-ends-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let repo = format!("b{}", super::super::engine::random_hex(4));
        lease_push(&engine.store, &repo);
        let blob = |bytes: &[u8]| {
            let digest = ctrs_image::store::sha256_digest(bytes);
            let mut w = pushed_blob_writer(&repo, &digest).unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap();
            (digest, bytes.len())
        };
        let (config, config_size) = blob(br#"{"os":"linux","architecture":"arm64","config":{},"rootfs":{"type":"layers","diff_ids":[]}}"#);
        let layer_type = "application/vnd.oci.image.layer.v1.tar+gzip";
        let (layer, layer_size) = blob(b"a pushed layer");
        let manifest = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config, "size": config_size},
            "layers": [{"mediaType": layer_type, "digest": layer, "size": layer_size}]})).unwrap();
        let manifest_digest = ctrs_image::store::sha256_digest(&manifest);
        put_manifest(&engine, &repo, &manifest_digest, manifest.clone()).unwrap();
        let host = ctrs_image::Platform::host_linux();
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [
            {"mediaType": OCI_MANIFEST, "digest": manifest_digest, "size": manifest.len(), "platform": {"os": host.os, "architecture": host.architecture}}]})).unwrap();
        let index_digest = ctrs_image::store::sha256_digest(&index);
        put_manifest(&engine, &repo, "latest", index).unwrap();
        assert!(remembers(&repo), "the build's push is remembered while it runs");

        let built = super::super::builder::retag_pushed_names(&engine, &["app:built".to_owned()], &repo, ctrs_image::store::Previous::Forgotten).unwrap();
        assert_eq!(built[0].root.as_deref(), Some(index_digest.as_str()));
        assert!(!remembers(&repo), "nothing of the push stays once the build has named its result");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// CTRS-270: what a build pushed stood in the store as an image under the
    /// name of its push until the build ended. `docker images` listed it, a
    /// prune took it from the build, and a daemon killed meanwhile left it.
    #[test]
    fn what_a_build_pushes_is_no_image_until_the_build_names_it() {
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-unnamed-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let repo = format!("b{}", super::super::engine::random_hex(4));
        let push = || {
            lease_push(&engine.store, &repo);
            let blob = |bytes: &[u8]| {
                let digest = ctrs_image::store::sha256_digest(bytes);
                let mut w = pushed_blob_writer(&repo, &digest).unwrap();
                w.write_all(bytes).unwrap();
                w.finish().unwrap();
                json!({"mediaType": "application/vnd.oci.image.config.v1+json", "digest": digest, "size": bytes.len()})
            };
            let config = blob(br#"{"os":"linux","architecture":"arm64","config":{},"rootfs":{"type":"layers","diff_ids":[]}}"#);
            let mut layer = blob(b"a pushed layer");
            layer["mediaType"] = json!("application/vnd.oci.image.layer.v1.tar+gzip");
            let manifest = json!({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": config, "layers": [layer]});
            put_manifest(&engine, &repo, "latest", manifest.to_string().into_bytes()).unwrap();
        };
        let names = |store: &ctrs_image::Store| store.images().unwrap().into_iter().map(|i| i.name).collect::<Vec<_>>();
        let blobs = || std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count();

        push();
        assert_eq!(names(&engine.store), [""; 0], "the build has named nothing yet");
        // The store as the next daemon finds it, had this one been killed.
        let after = ctrs_image::Store::open(&dir).unwrap();
        assert_eq!(names(&after), [""; 0]);

        let all = super::super::http::Request::internal("POST", "/images/prune", &[("filters", r#"{"dangling":["false"]}"#)], Vec::new());
        assert_eq!(super::super::ops::image_prune(&all, &engine).unwrap()["ImagesDeleted"], Value::Null, "a prune finds nothing of it");
        let built = super::super::builder::retag_pushed_names(&engine, &["app:1".to_owned(), "app:2".to_owned()], &repo, ctrs_image::store::Previous::Forgotten).unwrap();
        assert_eq!(built.len(), 2);
        assert_eq!(names(&engine.store), ["app:1", "app:2"]);
        assert_eq!(blobs(), 3, "the manifest, the config and the layer");

        for name in ["app:1", "app:2"] {
            engine.store.remove_image(name).unwrap();
        }
        assert_eq!(blobs(), 0);
        push();
        assert_eq!(blobs(), 3);
        super::super::builder::discard_pushed(&repo);
        assert_eq!((names(&engine.store), blobs()), (Vec::new(), 0), "a build that failed leaves nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_host_matches_the_host_network() {
        let dir = std::env::temp_dir().join(format!("ctrs-mirror-host-{}", std::process::id()));
        let networks = super::super::network::Networks::load(&dir).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(mirror_host(&networks), super::super::network::ip_str(networks.find("bridge").unwrap().gateway));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(mirror_host(&networks), super::super::ports::HOST_ADDR);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_file_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let p = std::env::temp_dir().join(format!("ctrs-mirror-token-{}", std::process::id()));
        // A leftover readable by everyone is replaced, not reused with its mode.
        std::fs::write(&p, "old").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_token(&p, "0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "0123456789abcdef0123456789abcdef");
        let _ = std::fs::remove_file(&p);
    }
}
