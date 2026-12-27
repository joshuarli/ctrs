//! CTRS-262: deleting an image frees the unpacked layers nothing uses, while
//! the engine runs. The real daemon, driven through its API, pulls from a
//! registry in this process and has a guest agent in this process too: one
//! that speaks the wire protocol and keeps a set of layer digests for its
//! store. What the real agent does with a collection is tested in
//! `ctrs-init` (`layers::tests`).
//!
//! Copies into containers and starts are tried here too, for the order in
//! which the guest is asked for them.
//!
//! The daemon keeps its agent's sockets in /run, so this needs root.
#![cfg(target_os = "linux")]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ctrs_proto::{Hello, LayerStored, Msg};
use serde_json::{Value, json};
use sha2::Digest as _;

const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const WAIT: Duration = Duration::from_secs(20);

fn digest(bytes: &[u8]) -> String {
    let hash = sha2::Sha256::digest(bytes);
    format!("sha256:{}", hash.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// A layer of one file, whose name makes it its own.
fn layer(name: &str) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(name.len() as u64);
    h.set_mode(0o644);
    b.append_data(&mut h, name, name.as_bytes()).unwrap();
    b.into_inner().unwrap()
}

fn layer_digest(name: &str) -> String {
    digest(&layer(name))
}

fn digests(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| layer_digest(n)).collect()
}

fn config(layers: &[&str]) -> Vec<u8> {
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let diff_ids: Vec<String> = layers.iter().map(|l| layer_digest(l)).collect();
    json!({"architecture": arch, "os": "linux", "config": {"Cmd": ["/app"]}, "rootfs": {"type": "layers", "diff_ids": diff_ids}}).to_string().into_bytes()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A registry on this machine. The body of a blob in `held` is sent only
/// once it is let go.
#[derive(Default)]
struct Registry {
    files: Mutex<HashMap<String, (&'static str, Vec<u8>)>>,
    held: Mutex<HashSet<String>>,
    let_go: Condvar,
}

impl Registry {
    fn start() -> (Arc<Registry>, u16) {
        let registry = Arc::new(Registry::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let serving = registry.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let registry = serving.clone();
                std::thread::spawn(move || registry.answer(conn));
            }
        });
        (registry, port)
    }

    /// Publishes `name:1`, made of `layers`; returns its config's digest.
    fn push(&self, name: &str, layers: &[&str]) -> String {
        let mut files = self.files.lock().unwrap();
        let mut add = |kind, media_type: &'static str, bytes: Vec<u8>| {
            let (digest, size) = (digest(&bytes), bytes.len());
            files.insert(format!("/v2/{name}/{kind}/{digest}"), (media_type, bytes));
            json!({"mediaType": media_type, "digest": digest, "size": size})
        };
        let config = add("blobs", CONFIG, config(layers));
        let layers: Vec<Value> = layers.iter().map(|l| add("blobs", LAYER, layer(l))).collect();
        let manifest = json!({"schemaVersion": 2, "mediaType": MANIFEST, "config": config, "layers": layers}).to_string().into_bytes();
        files.insert(format!("/v2/{name}/manifests/{}", digest(&manifest)), (MANIFEST, manifest.clone()));
        files.insert(format!("/v2/{name}/manifests/1"), (MANIFEST, manifest));
        config["digest"].as_str().unwrap().to_owned()
    }

    fn hold(&self, blob: &str) {
        self.held.lock().unwrap().insert(blob.to_owned());
    }

    fn release(&self, blob: &str) {
        self.held.lock().unwrap().remove(blob);
        self.let_go.notify_all();
    }

    fn answer(&self, mut conn: std::net::TcpStream) {
        let mut head = BufReader::new(conn.try_clone().unwrap());
        let mut request = String::new();
        let _ = head.read_line(&mut request);
        let mut line = String::new();
        while head.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
            line.clear();
        }
        let mut words = request.split(' ');
        let (method, path) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        let found = self.files.lock().unwrap().get(path).cloned();
        let (status, media_type, body) = match found {
            Some((media_type, body)) => ("200 OK", media_type, body),
            None if path == "/v2/" => ("200 OK", "application/json", b"{}".to_vec()),
            None => ("404 Not Found", "application/json", b"{}".to_vec()),
        };
        let _ = write!(conn, "HTTP/1.1 {status}\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nDocker-Content-Digest: {}\r\nConnection: close\r\n\r\n", body.len(), digest(&body));
        if method != "HEAD" {
            let held = self.held.lock().unwrap();
            drop(self.let_go.wait_while(held, |held| held.iter().any(|blob| path.ends_with(blob))).unwrap());
            let _ = conn.write_all(&body);
        }
    }
}

/// The agent's half of the wire protocol over a set of layer digests, which
/// outlives its restarts as the data disk does.
struct Guest {
    protocol: AtomicU16,
    layers: Mutex<BTreeSet<String>>,
    /// Each layer the host sent and the guest installed.
    installed: Mutex<Vec<String>>,
    /// How often the unpacking of each layer still ends halfway, as when the
    /// kernel ends it for want of memory.
    cut_short: Mutex<HashMap<String, usize>>,
    /// The layers the guest unpacks now, which those in `held` stay among.
    unpacking: Mutex<BTreeSet<String>>,
    held: Mutex<BTreeSet<String>>,
    /// A layer the guest answers for only once this is another.
    unanswered: Mutex<String>,
    answer: Condvar,
    collections: AtomicUsize,
    /// The copies into containers and the starts, as they came.
    log: Mutex<Vec<&'static str>>,
    /// The container whose `/file` the host asked for last.
    asked: Mutex<String>,
    /// The containers whose files the host had deleted.
    removed: Mutex<Vec<String>>,
    /// While set, a start is not answered.
    starting: AtomicBool,
    /// While set, new volumes are not filled.
    filling: AtomicBool,
    /// While set, filling one fails.
    full: AtomicBool,
    /// While set, the files of what the host had removed are still there.
    deleting: AtomicBool,
    /// What the host waited for the deletion of, one entry for each time.
    waited: Mutex<Vec<Vec<String>>>,
    /// What a network's DNS calls the container with an address there.
    names: Mutex<HashMap<[u8; 4], Vec<String>>>,
    /// The lines that the start with each address wrote into /etc/hosts.
    hosts: Mutex<HashMap<[u8; 4], Vec<String>>>,
    /// The links that it gave the DNS.
    links: Mutex<HashMap<[u8; 4], Vec<String>>>,
    /// The connection to the daemon of the life it lives now.
    control: Mutex<Option<UnixStream>>,
    boots: AtomicUsize,
    stop: AtomicBool,
}

impl Guest {
    fn has(&self, names: &[&str]) -> bool {
        let layers = self.layers.lock().unwrap();
        digests(names).iter().all(|d| layers.contains(d))
    }

    fn installs(&self, name: &str) -> usize {
        self.installed.lock().unwrap().iter().filter(|d| **d == layer_digest(name)).count()
    }

    fn install(&self, digest: &str) -> Vec<u8> {
        assert!(self.unpacking.lock().unwrap().insert(digest.to_owned()), "two unpackings of one layer race");
        while self.held.lock().unwrap().contains(digest) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.unpacking.lock().unwrap().remove(digest);
        self.layers.lock().unwrap().insert(digest.to_owned());
        self.installed.lock().unwrap().push(digest.to_owned());
        drop(self.answer.wait_while(self.unanswered.lock().unwrap(), |d| *d == digest).unwrap());
        encoded(Msg::LayerStored(LayerStored { unpacked_bytes: 1, elapsed_ns: 1 }))
    }

    /// One life of the agent: from its dial to the daemon to the end of the
    /// connection.
    fn serve(self: &Arc<Self>, dir: &Path) {
        let Ok(mut conn) = UnixStream::connect(dir.join(format!("h{}.sock", ctrs_proto::HOST_PORT))) else { return };
        let copies = UnixListener::bind(dir.join(format!("g{}.sock", ctrs_proto::COPY_PORT))).unwrap();
        let guest = self.clone();
        std::thread::spawn(move || {
            for conn in copies.incoming().flatten() {
                let guest = guest.clone();
                std::thread::spawn(move || guest.copy_job(conn));
            }
        });
        *self.control.lock().unwrap() = Some(conn.try_clone().unwrap());
        self.boots.fetch_add(1, Ordering::SeqCst);
        let hello = Hello { protocol: self.protocol.load(Ordering::SeqCst), init_start_ns: 1, ready_ns: 2, mem_total_kib: 1 << 20, mem_available_kib: 1 << 20 };
        let _ = conn.write_all(&encoded(Msg::Hello(hello)));
        while let Ok(frame) = read_frame(&mut conn) {
            let reply = match ctrs_proto::decode(&frame).unwrap() {
                Msg::Shutdown => return,
                Msg::LayerQuery(d) => encoded(Msg::LayerStatus(self.layers.lock().unwrap().contains(d))),
                Msg::LayerBegin(l) => {
                    let mut blob = vec![0; l.size as usize];
                    conn.read_exact(&mut blob).unwrap();
                    assert_eq!(digest(&blob), l.digest);
                    self.install(l.digest)
                }
                Msg::RetainLayers(used) => {
                    let used: HashSet<&str> = used.iter().collect();
                    self.layers.lock().unwrap().retain(|d| used.contains(d.as_str()));
                    continue;
                }
                Msg::Run(r) if r.mounts.iter().any(|m| m.contains("copyup")) && r.flags & ctrs_proto::run_flags::FILL_APART != 0 => {
                    self.log("to fill");
                    encoded(Msg::Error(ctrs_proto::VOLUMES_TO_FILL))
                }
                Msg::Run(r) => {
                    self.log("start");
                    wait_until("the start may end", || !self.starting.load(Ordering::SeqCst));
                    self.log("started");
                    self.names.lock().unwrap().insert(r.net.ip, r.net.dns_names.iter().map(str::to_owned).collect());
                    self.hosts.lock().unwrap().insert(r.net.ip, r.net.extra_hosts.iter().map(str::to_owned).collect());
                    self.links.lock().unwrap().insert(r.net.ip, ctrs_proto::net_opts::values(r.net.opts, ctrs_proto::net_opts::LINK).map(str::to_owned).collect());
                    let mut out = if self.protocol.load(Ordering::SeqCst) >= ctrs_proto::STARTS_APART_SINCE { encoded(Msg::Ack) } else { Vec::new() };
                    out.extend(encoded(Msg::Started { id: r.id, pid: 4242 }));
                    out
                }
                Msg::Names { ip, names, .. } => {
                    self.names.lock().unwrap().insert(ip, names.iter().map(str::to_owned).collect());
                    encoded(Msg::Ack)
                }
                Msg::Ping(v) => encoded(Msg::Pong(v)),
                Msg::StatsRequest => encoded(Msg::Error("no stats here")),
                Msg::UsageQuery => {
                    let mut out = Vec::new();
                    ctrs_proto::encode_usage::<&str>(&mut out, &[]);
                    out
                }
                Msg::Remove { id } => {
                    self.removed.lock().unwrap().push(id.to_owned());
                    continue;
                }
                Msg::RemoveVolume { name } => encoded(Msg::VolumeRemoved { name, error: None, left: "" }),
                Msg::SetTime(_) | Msg::Retain(_) | Msg::Kill { .. } | Msg::Unpublish { .. } | Msg::RemoveBridge { .. } | Msg::Resize { .. } => continue,
                other => encoded(Msg::Error(&format!("not in this guest: {other:?}"))),
            };
            if conn.write_all(&reply).is_err() {
                return;
            }
        }
    }

    fn copy_job(&self, mut conn: UnixStream) {
        let Ok(frame) = read_frame(&mut conn) else { return };
        let reply = match ctrs_proto::decode(&frame).unwrap() {
            Msg::LayerBegin(l) => {
                let mut blob = vec![0; l.size as usize + 1];
                if conn.read_exact(&mut blob).is_err() || blob.pop() != Some(ctrs_proto::LAYER_COMMIT) {
                    return;
                }
                assert_eq!(digest(&blob), l.digest);
                if let Some(left) = self.cut_short.lock().unwrap().get_mut(l.digest).filter(|left| **left > 0) {
                    *left -= 1;
                    return;
                }
                self.install(l.digest)
            }
            Msg::CollectLayers(used) => {
                let reply = if self.protocol.load(Ordering::SeqCst) < ctrs_proto::COLLECT_LAYERS_SINCE {
                    encoded(Msg::Error("expected a copy request"))
                } else {
                    let used: HashSet<&str> = used.iter().collect();
                    self.layers.lock().unwrap().retain(|d| used.contains(d.as_str()));
                    encoded(Msg::Ack)
                };
                self.collections.fetch_add(1, Ordering::SeqCst);
                reply
            }
            Msg::Copy(c) if c.op == ctrs_proto::copy_op::IN => {
                self.log("copy");
                let whole = read_chunks(&mut conn).is_ok();
                // Unpacking what has come takes a while.
                std::thread::sleep(Duration::from_millis(100));
                self.log(if whole { "copied" } else { "cut short" });
                encoded(Msg::CopyDone)
            }
            Msg::Copy(c) if c.op == ctrs_proto::copy_op::FILL => {
                assert!(c.mounts.iter().any(|m| m.contains("copyup")) && !c.layers.is_empty());
                self.log("fill");
                if self.full.load(Ordering::SeqCst) {
                    let _ = conn.write_all(&encoded(Msg::Error("No space left on device")));
                    return;
                }
                wait_until("the fill may end", || !self.filling.load(Ordering::SeqCst));
                self.log("filled");
                encoded(Msg::Ack)
            }
            Msg::Copy(c) if c.op == ctrs_proto::copy_op::REMOVED => {
                self.waited.lock().unwrap().push(c.layers.iter().map(str::to_owned).collect());
                while self.deleting.load(Ordering::SeqCst) {
                    if self.control.lock().unwrap().is_none() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                encoded(if c.layers.iter().any(|n| n == "stuck") { Msg::Error("it is still mounted") } else { Msg::Ack })
            }
            // `docker top C never`: a process whose memory map can't be read.
            Msg::TopQuery { ps_args: Some(args), .. } if args.iter().any(|a| a == "never") => {
                self.log("top");
                return wait_until("the agent gives up", || !self.filling.load(Ordering::SeqCst));
            }
            Msg::TopQuery { .. } => {
                let mut out = Vec::new();
                ctrs_proto::encode_top(&mut out, &["PID\tCMD", "7\tserver"]);
                out
            }
            Msg::Copy(c) if c.op == ctrs_proto::copy_op::STAT && c.path == "/file" => {
                *self.asked.lock().unwrap() = c.id.to_owned();
                encoded(Msg::CopyStat { entry: ctrs_proto::FsEntry { name: "file", mode: 0o100_644, size: 1, mtime: 0, mtime_nsec: 0, ino: 1 }, link: "" })
            }
            other => encoded(Msg::Error(&format!("not in this guest: {other:?}"))),
        };
        let _ = conn.write_all(&reply);
    }

    fn log(&self, what: &'static str) {
        self.log.lock().unwrap().push(what);
    }

    fn logged(&self) -> Vec<&'static str> {
        self.log.lock().unwrap().clone()
    }
}

/// Reads an archive as `copy_flags::CHUNKED` sends it, up to the empty chunk.
fn read_chunks(conn: &mut UnixStream) -> io::Result<()> {
    loop {
        let mut len = [0; 4];
        conn.read_exact(&mut len)?;
        let mut chunk = vec![0; u32::from_le_bytes(len) as usize];
        conn.read_exact(&mut chunk)?;
        if chunk.is_empty() {
            return Ok(());
        }
    }
}

fn encoded(msg: Msg<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    msg.encode(&mut out);
    out
}

fn read_frame(conn: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut frame = vec![0; 4];
    conn.read_exact(&mut frame)?;
    frame.resize(ctrs_proto::frame_len(frame[..4].try_into().unwrap()).unwrap(), 0);
    conn.read_exact(&mut frame[4..])?;
    Ok(frame)
}

/// The daemon with its registry and guest.
struct Engine {
    dir: PathBuf,
    daemon: Child,
    guest: Arc<Guest>,
    registry: Arc<Registry>,
    port: u16,
}

impl Engine {
    /// None, after saying so, without root.
    fn start(name: &str, agent_protocol: u16) -> Option<Engine> {
        if !ctrs_vmm::Vm::is_supported() {
            eprintln!("skipped: the daemon needs root to keep its agent's sockets");
            return None;
        }
        let dir = std::env::temp_dir().join(format!("ctrs-layers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // What a daemon killed during a load leaves behind.
        let unfinished = dir.join("data/tmp/ingest.1.1");
        std::fs::create_dir_all(dir.join("data/tmp")).unwrap();
        std::fs::set_permissions(dir.join("data"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&unfinished, b"half a layer").unwrap();
        // The process the daemon starts as its agent only has to live; the
        // guest here answers for it.
        let agent = dir.join("agent");
        std::fs::write(&agent, format!("#!/bin/sh\necho $$ > {}/agent.pid\nexec sleep 300\n", dir.display())).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_ctrs"))
            .arg("daemon")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", &dir)
            .env("CTRS_STATE_DIR", dir.join("state"))
            .env("CTRS_DATA_DIR", dir.join("data"))
            .env("CTRS_SOCKET", dir.join("docker.sock"))
            .env("CTRS_AGENT", &agent)
            .env("CTRS_IDLE_SECS", "0")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap())
            .spawn()
            .unwrap();
        let guest = Arc::new(Guest {
            protocol: AtomicU16::new(agent_protocol),
            layers: Mutex::default(),
            installed: Mutex::default(),
            cut_short: Mutex::default(),
            unpacking: Mutex::default(),
            held: Mutex::default(),
            unanswered: Mutex::default(),
            answer: Condvar::new(),
            collections: AtomicUsize::new(0),
            log: Mutex::default(),
            asked: Mutex::default(),
            removed: Mutex::default(),
            filling: AtomicBool::new(false),
            full: AtomicBool::new(false),
            deleting: AtomicBool::new(false),
            waited: Mutex::default(),
            names: Mutex::default(),
            hosts: Mutex::default(),
            links: Mutex::default(),
            starting: AtomicBool::new(false),
            control: Mutex::default(),
            boots: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let (engine, serving) = (daemon.id(), guest.clone());
        std::thread::spawn(move || {
            while !serving.stop.load(Ordering::SeqCst) {
                if let Some(newest) = agent_dirs(engine).last() {
                    serving.serve(newest);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let (registry, port) = Registry::start();
        let engine = Engine { dir, daemon, guest, registry, port };
        wait_until("the daemon answers", || engine.connect("GET", "/_ping", b"").is_ok());
        engine.ok("GET", "/_ping", b"");
        assert!(!unfinished.exists(), "a killed load's file takes its space for ever");
        Some(engine)
    }

    fn image(&self, name: &str) -> String {
        format!("localhost:{}/{name}", self.port)
    }

    /// Sends a request and returns the connection its answer comes on.
    fn connect(&self, method: &str, path: &str, body: &[u8]) -> io::Result<UnixStream> {
        let mut conn = UnixStream::connect(self.dir.join("docker.sock"))?;
        conn.set_read_timeout(Some(WAIT))?;
        write!(conn, "{method} {path} HTTP/1.1\r\nHost: ctrs\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())?;
        conn.write_all(body)?;
        Ok(conn)
    }

    /// The status and the rest of the answer.
    fn request(&self, method: &str, path: &str, body: &[u8]) -> (u16, String) {
        let mut answer = Vec::new();
        let read = self.connect(method, path, body).unwrap().read_to_end(&mut answer);
        let answer = String::from_utf8_lossy(&answer).into_owned();
        read.unwrap_or_else(|e| panic!("{method} {path}: {e}: {answer}"));
        let status = answer.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        (status, answer)
    }

    fn ok(&self, method: &str, path: &str, body: &[u8]) -> String {
        let (status, answer) = self.request(method, path, body);
        assert!((200..300).contains(&status) && !answer.contains("\"error\""), "{method} {path}: {answer}\n{}", self.log());
        answer
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    fn start_pull(&self, name: &str) -> UnixStream {
        self.connect("POST", &format!("/images/create?fromImage={}&tag=1", self.image(name)), b"").unwrap()
    }

    fn pull(&self, name: &str) {
        self.ok("POST", &format!("/images/create?fromImage={}&tag=1", self.image(name)), b"");
    }

    /// `docker load` of `name:1`, with one layer of that name: into the
    /// store alone, not the guest.
    fn load(&self, name: &str) {
        self.load_layers(name, &[name]);
    }

    fn load_layers(&self, name: &str, layers: &[&str]) {
        let mut archive = tar::Builder::new(Vec::new());
        let manifest = json!([{"Config": "config.json", "RepoTags": [format!("{name}:1")], "Layers": layers}]).to_string();
        let files = [("config.json", config(layers)), ("manifest.json", manifest.into_bytes())];
        for (file, bytes) in files.into_iter().chain(layers.iter().map(|l| (*l, layer(l)))) {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o644);
            archive.append_data(&mut h, file, &bytes[..]).unwrap();
        }
        self.ok("POST", "/images/load", &archive.into_inner().unwrap());
    }

    fn delete(&self, name: &str) {
        self.ok("DELETE", &format!("/images/{}:1", self.image(name)), b"");
    }

    fn create(&self, container: &str, image: &str) {
        let body = json!({"Image": format!("{}:1", self.image(image)), "HostConfig": {"NetworkMode": "none"}}).to_string();
        self.ok("POST", &format!("/containers/create?name={container}"), body.as_bytes());
    }

    /// Has the container `name` made, whose image of that name is not in the
    /// guest yet, and runs `f` once its layer is there, before the container.
    fn while_created(&self, name: &str, body: &serde_json::Value, f: impl FnOnce()) {
        *self.guest.unanswered.lock().unwrap() = layer_digest(name);
        std::thread::scope(|s| {
            let create = s.spawn(|| self.ok("POST", &format!("/containers/create?name={name}"), body.to_string().as_bytes()));
            wait_until("the create's layer is unpacked", || self.guest.has(&[name]));
            f();
            *self.guest.unanswered.lock().unwrap() = String::new();
            self.guest.answer.notify_all();
            create.join().unwrap();
        });
    }

    /// The start of a copy into `container`, whose archive has yet to come.
    fn start_copy(&self, container: &str, archive: &[u8]) -> UnixStream {
        let mut conn = UnixStream::connect(self.dir.join("docker.sock")).unwrap();
        conn.set_read_timeout(Some(WAIT)).unwrap();
        write!(conn, "PUT /containers/{container}/archive?path=/ HTTP/1.1\r\nHost: ctrs\r\nContent-Length: {}\r\n\r\n", archive.len()).unwrap();
        conn
    }

    /// Runs `f`, and returns once a collection it led to has run.
    fn collects(&self, f: impl FnOnce()) {
        let before = self.guest.collections.load(Ordering::SeqCst);
        f();
        wait_until("a collection has run", || self.guest.collections.load(Ordering::SeqCst) > before);
    }

    /// A collection, for an image the guest never had.
    fn collect(&self) {
        self.load("elsewhere");
        self.collects(|| {
            self.ok("DELETE", "/images/elsewhere:1", b"");
        });
    }

    fn layers_become(&self, names: &[&str]) {
        let want = digests(names);
        let deadline = Instant::now() + WAIT;
        while *self.guest.layers.lock().unwrap() != want {
            assert!(Instant::now() < deadline, "the guest has {:?}, not {names:?} ({want:?})\n{}", self.guest.layers.lock().unwrap(), self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The folders of the agents that an engine has started, the newest last.
fn agent_dirs(engine: u32) -> Vec<PathBuf> {
    let of = format!("ctrs-agent-{engine}-");
    let dirs = std::fs::read_dir("/run").unwrap().flatten();
    let mut dirs: Vec<(u64, PathBuf)> = dirs.filter_map(|d| Some((d.file_name().to_str()?.strip_prefix(&of)?.parse().ok()?, d.path()))).collect();
    dirs.sort_unstable();
    dirs.into_iter().map(|(_, dir)| dir).collect()
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.guest.stop.store(true, Ordering::SeqCst);
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        self.stop_agent();
        for dir in agent_dirs(self.daemon.id()) {
            let _ = std::fs::remove_dir_all(dir);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Engine {
    /// Ends the agent as if it died: its process and its connection.
    fn stop_agent(&self) {
        if let Some(conn) = self.guest.control.lock().unwrap().take() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
        if let Some(pid) = std::fs::read_to_string(self.dir.join("agent.pid")).ok().and_then(|p| p.trim().parse::<libc::pid_t>().ok()) {
            // SAFETY: signalling the placeholder this test's daemon started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// `docker rmi` and `docker image prune` free the layers only the deleted
/// image had, with a container running all along; layers another image or a
/// container uses stay.
#[test]
fn deleting_an_image_frees_its_unshared_layers_while_a_container_runs() {
    let Some(engine) = Engine::start("delete", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["base", "web"]);
    engine.registry.push("old", &["base", "old-1", "old-2"]);
    engine.registry.push("unused", &["base", "unused"]);
    for name in ["web", "old", "unused"] {
        engine.pull(name);
    }
    engine.layers_become(&["base", "web", "old-1", "old-2", "unused"]);
    engine.create("server", "web");
    engine.ok("POST", "/containers/server/start", b"");

    engine.delete("old");
    engine.layers_become(&["base", "web", "unused"]);
    engine.ok("POST", "/images/prune?filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D", b"");
    engine.layers_become(&["base", "web"]);

    assert!(engine.ok("GET", "/containers/server/json", b"").contains("\"Running\":true"));
    assert_eq!(engine.guest.boots.load(Ordering::SeqCst), 1, "without a restart of the agent");
}

/// A pull's layers are in the guest before its image has a record. Another
/// image deleted right then takes none of them, so the pull ends with an
/// image that is all there: a create sends the guest nothing again.
#[test]
fn a_collection_during_a_pull_spares_its_layers() {
    let Some(engine) = Engine::start("pull", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("old", &["base", "old"]);
    let config = engine.registry.push("new", &["base", "new"]);
    engine.pull("old");
    engine.registry.hold(&config);
    let mut pull = engine.start_pull("new");
    wait_until("the pull's layers are unpacked", || engine.guest.has(&["base", "new"]));
    assert!(!engine.ok("GET", "/images/json", b"").contains("/new:1"), "the pull has no record yet");

    engine.delete("old");
    engine.layers_become(&["base", "new"]);
    assert!(engine.guest.collections.load(Ordering::SeqCst) > 0);

    engine.registry.release(&config);
    let mut lines = String::new();
    pull.read_to_string(&mut lines).unwrap();
    assert!(lines.contains("Downloaded newer image"), "{lines}\n{}", engine.log());
    engine.create("server", "new");
    engine.layers_become(&["base", "new"]);
    assert_eq!((engine.guest.installs("base"), engine.guest.installs("new")), (1, 1), "each layer was unpacked once");
}

/// The layers of an image that a container is to mount are in the guest before
/// the container has a record. The image deleted right then takes none of
/// them; the container removed, nothing uses them.
#[test]
fn a_collection_during_a_create_spares_its_layers() {
    let Some(engine) = Engine::start("create", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let body = json!({"Image": format!("{}:1", engine.image("web")), "HostConfig": {"NetworkMode": "none", "Mounts": [{"Type": "image", "Source": "mounted:1", "Target": "/mnt"}]}});
    engine.load("mounted");
    engine.while_created("mounted", &body, || {
        engine.collects(|| {
            engine.ok("DELETE", "/images/mounted:1", b"");
        });
    });
    // The first may have begun before the create ended.
    engine.collect();
    engine.collect();
    engine.layers_become(&["web", "mounted"]);
    engine.ok("DELETE", "/containers/mounted", b"");
    engine.layers_become(&["web"]);
}

/// The image that a container is made of is in use before the container has a
/// record: a deletion takes its name at most. The image itself used to go,
/// and the container ran but could never be committed.
#[test]
fn an_image_is_in_use_while_a_container_is_made_of_it() {
    let Some(engine) = Engine::start("making", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.create("beside", "web");
    engine.load("run");
    engine.while_created("run", &json!({"Image": "run:1", "HostConfig": {"NetworkMode": "none"}}), || {
        let (status, said) = engine.request("DELETE", "/images/run:1", b"");
        assert!(status == 409 && said.contains("must be forced"), "{status} {said}");
        engine.ok("POST", "/images/prune?filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D", b"");
        let said = engine.ok("DELETE", "/images/run:1?force=1", b"");
        assert!(said.contains("Untagged") && !said.contains("Deleted"), "{said}");
        engine.collect();
    });
    engine.collect();
    engine.layers_become(&["web", "run"]);
    assert!(engine.ok("GET", "/images/json", b"").contains(&digest(&config(&["run"]))), "no commit without it");
    engine.ok("DELETE", "/containers/run", b"");
    engine.ok("POST", "/images/prune", b"");
    engine.layers_become(&["web"]);
    let (status, said) = engine.request("POST", "/containers/create", br#"{"Image": "run:1"}"#);
    assert!(status == 404 && said.contains("No such image"), "{status} {said}");
}

/// A create has the guest fill a new volume from the image, while other
/// containers start, and the start leaves the volume as it is by then.
#[test]
fn a_volume_is_filled_at_the_create_and_holds_up_no_other_container() {
    let Some(engine) = Engine::start("fill", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let create = |name: &str, volume: &str| {
        let body = json!({"Image": format!("{}:1", engine.image("web")), "HostConfig": {"NetworkMode": "none", "Binds": [format!("{volume}:/data")]}}).to_string();
        engine.ok("POST", &format!("/containers/create?name={name}"), body.as_bytes());
    };
    engine.create("beside", "web");
    engine.guest.filling.store(true, Ordering::SeqCst);
    std::thread::scope(|s| {
        let create = s.spawn(|| create("filling", "new"));
        wait_until("the volume is being filled", || engine.guest.logged() == ["fill"]);
        engine.ok("POST", "/containers/beside/start", b"");
        assert!(!create.is_finished());
        engine.guest.filling.store(false, Ordering::SeqCst);
        create.join().unwrap();
    });
    engine.ok("POST", "/containers/filling/start", b"");
    assert_eq!(engine.guest.logged(), ["fill", "start", "started", "filled", "start", "started"]);

    // What couldn't be filled then is filled at the first start, and only
    // then: the container may have deleted the files since.
    engine.guest.log.lock().unwrap().clear();
    engine.guest.full.store(true, Ordering::SeqCst);
    create("later", "other");
    engine.guest.full.store(false, Ordering::SeqCst);
    engine.ok("POST", "/containers/later/start", b"");
    assert_eq!(engine.guest.logged(), ["fill", "to fill", "fill", "filled", "start", "started"]);
}

/// `docker rm`, `docker volume rm` and the prunes answer once the guest has
/// deleted the files, as whoever removes something on a full disk needs the
/// room. Nothing else waits, and the names are free at once.
#[test]
fn a_removal_is_answered_once_its_space_is_free() {
    let Some(mut engine) = Engine::start("removal", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let id = |name: &str| {
        let answer = engine.ok("GET", &format!("/containers/{name}/json"), b"");
        serde_json::from_str::<Value>(answer.split_once("\r\n\r\n").unwrap().1).unwrap()["Id"].as_str().unwrap().to_owned()
    };
    let volume = |name: &str| drop(engine.ok("POST", "/volumes/create", json!({"Name": name}).to_string().as_bytes()));
    engine.create("one", "web");
    engine.create("two", "web");
    let (one, two) = (id("one"), id("two"));
    for name in ["data", "more", "less"] {
        volume(name);
    }
    let removals = [
        ("DELETE", "/containers/one", vec![one]),
        ("DELETE", "/volumes/data", vec!["data".to_owned()]),
        ("POST", "/containers/prune", vec![two]),
        ("POST", "/volumes/prune?filters=%7B%22all%22%3A%5B%22true%22%5D%7D", vec!["less".to_owned(), "more".to_owned()]),
    ];
    for (method, path, names) in removals {
        engine.guest.deleting.store(true, Ordering::SeqCst);
        std::thread::scope(|s| {
            let removal = s.spawn(|| engine.ok(method, path, b""));
            wait_until("the host waits for the guest", || !engine.guest.waited.lock().unwrap().is_empty());
            let mut waited = engine.guest.waited.lock().unwrap().pop().unwrap();
            waited.sort();
            assert_eq!(waited, names, "{method} {path}");
            // Beside it, by the same name too.
            if path == "/volumes/data" {
                volume("data");
                engine.ok("GET", "/volumes/data", b"");
            } else if path == "/containers/one" {
                engine.create("one", "web");
                engine.ok("POST", "/containers/one/start", b"");
            }
            engine.ok("GET", "/containers/json", b"");
            assert!(!removal.is_finished(), "{method} {path}");
            engine.guest.deleting.store(false, Ordering::SeqCst);
            removal.join().unwrap();
        });
        // Taken by the prune otherwise.
        if path == "/volumes/data" {
            engine.ok("DELETE", "/volumes/data", b"");
            engine.guest.waited.lock().unwrap().clear();
        }
    }

    // Files that stay are said to, and the removal is one all the same.
    volume("stuck");
    engine.ok("DELETE", "/volumes/stuck", b"");
    assert!(engine.log().lines().any(|l| l.contains("not all files of a removed container or volume may be deleted") && l.contains("it is still mounted")), "{}", engine.log());
    engine.guest.waited.lock().unwrap().clear();

    // An `--rm` container's end waits for nothing.
    engine.guest.deleting.store(true, Ordering::SeqCst);
    let body = json!({"Image": format!("{}:1", engine.image("web")), "Volumes": {"/anonymous": {}}, "HostConfig": {"NetworkMode": "none", "AutoRemove": true}}).to_string();
    engine.ok("POST", "/containers/create?name=once", body.as_bytes());
    engine.ok("POST", "/containers/once/start", b"");
    let once = id("once");
    let exited = encoded(Msg::Exited(ctrs_proto::Exited { id: &once, code: 0, setup_ns: 1, run_ns: 1, oom_killed: false }));
    engine.guest.control.lock().unwrap().as_mut().unwrap().write_all(&exited).unwrap();
    wait_until("it is gone", || engine.request("GET", "/containers/once/json", b"").0 == 404);
    assert!(engine.guest.waited.lock().unwrap().is_empty());

    // The guest's end is the removal's too: its next start deletes the rest.
    volume("cut-short");
    std::thread::scope(|s| {
        let removal = s.spawn(|| engine.ok("DELETE", "/volumes/cut-short", b""));
        wait_until("the host waits for the guest", || !engine.guest.waited.lock().unwrap().is_empty());
        engine.stop_agent();
        removal.join().unwrap();
    });

    // And the daemon stops as ever.
    engine.guest.waited.lock().unwrap().clear();
    volume("last");
    let last = engine.connect("DELETE", "/volumes/last", b"").unwrap();
    wait_until("the host waits for the guest", || !engine.guest.waited.lock().unwrap().is_empty());
    engine.ok("POST", "/ctrs/shutdown", b"");
    engine.stop_agent();
    wait_until("the daemon exits", || engine.daemon.try_wait().unwrap().is_some());
    drop(last);
}

/// An agent from before protocol 19 is asked for nothing that it does not
/// know, and deletes what it is told to as it did.
#[test]
fn an_older_agents_removals_are_answered_at_once() {
    let Some(engine) = Engine::start("removal-older", ctrs_proto::REMOVED_SINCE - 1) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.create("one", "web");
    engine.guest.deleting.store(true, Ordering::SeqCst);
    engine.ok("DELETE", "/containers/one", b"");
    engine.ok("POST", "/containers/prune", b"");
    wait_until("the guest is told", || engine.guest.removed.lock().unwrap().len() == 1);
    assert!(engine.guest.waited.lock().unwrap().is_empty());
}

/// An agent from before protocol 21 deletes a `--rm` container when it exits,
/// whatever is to come after: a restart of one is refused, and it runs on.
#[test]
fn an_older_agents_container_is_not_lost_to_a_restart() {
    let Some(engine) = Engine::start("restart-older", ctrs_proto::KEEP_SINCE - 1) else { return };
    engine.load("web");
    engine.ok("POST", "/containers/create?name=one", br#"{"Image":"web:1","Cmd":["x"],"HostConfig":{"NetworkMode":"none","AutoRemove":true}}"#);
    engine.ok("POST", "/containers/one/start", b"");
    let (status, said) = engine.request("POST", "/containers/one/restart?t=0", b"");
    assert!(status == 500 && said.contains("Cannot restart container") && said.contains("it was left running"), "{status} {said}");
    assert!(engine.ok("GET", "/containers/one/json", b"").contains(r#""Status":"running""#));
}

/// The first container of an image waits for its own layers alone, which come
/// in once for whoever needs them, and never too many at a time.
#[test]
fn an_image_does_not_wait_for_another_ones_layers() {
    let Some(engine) = Engine::start("two-images", ctrs_proto::PROTOCOL) else { return };
    let names: Vec<String> = (0..6).map(|n| format!("large{n}")).collect();
    let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
    engine.load_layers("large", &names);
    // It shares one with the large image.
    names.push("own");
    engine.load_layers("shares", &["large0", "own"]);
    engine.load("small");
    engine.guest.held.lock().unwrap().extend(digests(&names));
    let create = |image: &str| drop(engine.ok("POST", "/containers/create", json!({"Image": format!("{image}:1"), "HostConfig": {"NetworkMode": "none"}}).to_string().as_bytes()));
    let unpacking = || engine.guest.unpacking.lock().unwrap().len();
    std::thread::scope(|s| {
        let large = s.spawn(|| create("large"));
        wait_until("four of its layers are being unpacked", || unpacking() == 4);
        let shares = s.spawn(|| create("shares"));
        wait_until("the other image's own layer is too", || engine.guest.unpacking.lock().unwrap().contains(&layer_digest("own")));
        create("small");
        assert_eq!(unpacking(), 5, "more of one image, or one layer twice");
        assert!(!large.is_finished() && !shares.is_finished());
        engine.guest.held.lock().unwrap().clear();
        large.join().unwrap();
        shares.join().unwrap();
    });
    assert!(names.iter().all(|l| engine.guest.installs(l) == 1));
}

/// Several large layers at once can be too much for a small guest's memory.
/// The kernel ends one's unpacking then, which is done again by itself.
#[test]
fn a_layer_cut_short_beside_others_is_unpacked_again_alone() {
    let Some(engine) = Engine::start("memory", ctrs_proto::PROTOCOL) else { return };
    engine.load_layers("big", &["one", "two", "three"]);
    engine.guest.cut_short.lock().unwrap().extend([(layer_digest("two"), 1), (layer_digest("three"), 1)]);
    engine.ok("POST", "/containers/create", json!({"Image": "big:1", "HostConfig": {"NetworkMode": "none"}}).to_string().as_bytes());
    assert_eq!(["one", "two", "three"].map(|l| engine.guest.installs(l)), [1, 1, 1]);

    // One that the guest has no memory for at all, and later has.
    engine.load("huge");
    let body = json!({"Image": "huge:1", "HostConfig": {"NetworkMode": "none"}}).to_string();
    engine.guest.cut_short.lock().unwrap().insert(layer_digest("huge"), 2);
    let (status, why) = engine.request("POST", "/containers/create", body.as_bytes());
    assert!(status == 500 && why.contains("it was cut short twice; the guest stopped, or has too little free memory for it"), "{status} {why}");
    engine.ok("POST", "/containers/create", body.as_bytes());
}

/// overlayfs stacks 500 directories, and a container's init layer is one.
#[test]
fn an_image_with_too_many_layers_is_refused_before_anything_is_made() {
    let Some(engine) = Engine::start("many", ctrs_proto::PROTOCOL) else { return };
    let names: Vec<String> = (0..=ctrs_proto::MAX_LAYERS).map(|n| format!("layer{n}")).collect();
    let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
    engine.registry.push("over", &names);
    names.pop();
    // The same layer again is stacked once.
    names.push(names[0]);
    engine.registry.push("most", &names);
    engine.pull("over");
    engine.pull("most");
    let body = |image: &str| json!({"Image": format!("{}:1", engine.image(image)), "HostConfig": {"NetworkMode": "none"}}).to_string();
    let (status, why) = engine.request("POST", "/containers/create", body("over").as_bytes());
    assert_eq!(status, 400, "{why}");
    assert!(why.contains("has 500 layers, and a container can have at most 499"), "{why}");
    let left = engine.ok("GET", "/containers/json?all=1", b"");
    assert!(left.ends_with("\r\n\r\n[]\n"), "{left}");
    engine.ok("POST", "/containers/create", body("most").as_bytes());
}

/// A large layer takes the guest seconds. Meanwhile containers whose layers it
/// has are made and started, and nothing asked of the guest waits.
#[test]
fn a_layer_being_unpacked_holds_up_no_other_container() {
    let Some(engine) = Engine::start("unpack", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.load("large");
    *engine.guest.unanswered.lock().unwrap() = layer_digest("large");
    std::thread::scope(|s| {
        let create = s.spawn(|| engine.ok("POST", "/containers/create", json!({"Image": "large:1", "HostConfig": {"NetworkMode": "none"}}).to_string().as_bytes()));
        wait_until("the layer is being unpacked", || engine.guest.has(&["large"]));
        let (started, start) = std::sync::mpsc::channel();
        let engine = &engine;
        s.spawn(move || {
            engine.create("beside", "web");
            engine.ok("POST", "/containers/beside/start", b"");
            let _ = started.send(());
        });
        let start = start.recv_timeout(Duration::from_secs(10));
        let unpacking = !create.is_finished();
        *engine.guest.unanswered.lock().unwrap() = String::new();
        engine.guest.answer.notify_all();
        create.join().unwrap();
        assert!(start.is_ok() && unpacking, "the start waited for the other image's layer");
    });
}

/// A pull its client leaves holds nothing after it: what it had unpacked
/// goes, without waiting for an image to be deleted.
#[test]
fn a_cancelled_pull_lets_go_of_its_layers() {
    let Some(engine) = Engine::start("cancel", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("kept", &["base", "kept"]);
    let config = engine.registry.push("left", &["base", "left"]);
    engine.pull("kept");
    engine.registry.hold(&config);
    let pull = engine.start_pull("left");
    wait_until("the pull's layers are unpacked", || engine.guest.has(&["left"]));
    drop(pull);
    engine.layers_become(&["base", "kept"]);
}

/// An agent from before protocol 15 is never asked to collect while it
/// runs, and frees the layers at its next start, as it always did.
#[test]
fn an_older_agent_frees_the_layers_at_its_next_start() {
    let Some(engine) = Engine::start("older", ctrs_proto::COLLECT_LAYERS_SINCE - 1) else { return };
    engine.registry.push("web", &["base", "web"]);
    engine.registry.push("old", &["base", "old"]);
    engine.pull("web");
    engine.pull("old");
    engine.delete("old");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(engine.guest.collections.load(Ordering::SeqCst), 0, "asked an agent that does not know the message");
    assert!(engine.guest.has(&["base", "web", "old"]));

    engine.stop_agent();
    let before = engine.guest.boots.load(Ordering::SeqCst);
    engine.create("server", "web");
    assert_eq!(engine.guest.boots.load(Ordering::SeqCst), before + 1);
    engine.layers_become(&["base", "web"]);
}

/// With no guest awake, a delete starts none: its next boot collects.
#[test]
fn a_delete_does_not_wake_the_guest() {
    let Some(engine) = Engine::start("asleep", ctrs_proto::PROTOCOL) else { return };
    engine.load("loaded");
    engine.ok("DELETE", "/images/loaded:1", b"");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(engine.guest.boots.load(Ordering::SeqCst), 0);
    assert!(!engine.dir.join("agent.pid").exists(), "the daemon started an agent");
}

/// A copy into a stopped container has the container's root mounted on its
/// own: a program started meanwhile would never see the rest of it. The
/// start waits for the copy, as Docker's does, also for one the client left.
#[test]
fn a_start_waits_for_a_copy_into_the_container() {
    let Some(engine) = Engine::start("copy-start", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let archive = layer("file");
    for (container, whole) in [("copied", true), ("left", false)] {
        engine.create(container, "web");
        engine.guest.log.lock().unwrap().clear();
        let mut copy = engine.start_copy(container, &archive);
        copy.write_all(&archive[..600]).unwrap();
        wait_until("the copy has begun", || engine.guest.logged() == ["copy"]);
        std::thread::scope(|s| {
            let start = s.spawn(|| engine.ok("POST", &format!("/containers/{container}/start"), b""));
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(engine.guest.logged(), ["copy"], "the start did not wait");
            if whole {
                copy.write_all(&archive[600..]).unwrap();
                let mut status = [0; 12];
                copy.read_exact(&mut status).unwrap();
                assert_eq!(&status, b"HTTP/1.1 200");
            } else {
                copy.shutdown(std::net::Shutdown::Both).unwrap();
            }
            start.join().unwrap();
        });
        assert_eq!(engine.guest.logged(), ["copy", if whole { "copied" } else { "cut short" }, "start", "started"]);
    }
}

/// And a copy waits for a start under way: the guest would not know the
/// container for a running one yet.
#[test]
fn a_copy_waits_for_the_start_of_the_container() {
    let Some(engine) = Engine::start("start-copy", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.create("c", "web");
    engine.guest.starting.store(true, Ordering::SeqCst);
    let archive = layer("file");
    std::thread::scope(|s| {
        let start = s.spawn(|| engine.ok("POST", "/containers/c/start", b""));
        wait_until("the start has begun", || engine.guest.logged() == ["start"]);
        let copy = s.spawn(|| engine.ok("PUT", "/containers/c/archive?path=/", &archive));
        std::thread::sleep(Duration::from_millis(300));
        let meanwhile = engine.guest.logged();
        engine.guest.starting.store(false, Ordering::SeqCst);
        start.join().unwrap();
        copy.join().unwrap();
        assert_eq!(meanwhile, ["start"], "the copy did not wait");
    });
    assert_eq!(engine.guest.logged(), ["start", "started", "copy", "copied"]);
}

/// Two mounts of one stopped container's root undo each other's work.
#[test]
fn copies_into_a_stopped_container_take_turns() {
    let Some(engine) = Engine::start("copies", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.create("c", "web");
    let archive = layer("file");
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| engine.ok("PUT", "/containers/c/archive?path=/", &archive));
        }
    });
    assert_eq!(engine.guest.logged(), ["copy", "copied"].repeat(3));
}

/// A renamed container is found by its new name at once, and by the old one
/// no more: another may have taken that. Also one renamed as it starts.
#[test]
fn a_renamed_container_has_its_new_name_on_its_network() {
    let Some(engine) = Engine::start("renamed", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.ok("POST", "/networks/create", br#"{"Name":"n","IPAM":{"Config":[{"Subnet":"10.77.0.0/24"}]}}"#);
    let make = |name: &str, last: u8| {
        let endpoint = json!({"n": {"Aliases": ["service"], "IPAMConfig": {"IPv4Address": format!("10.77.0.{last}")}}});
        let body = json!({"Image": format!("{}:1", engine.image("web")), "HostConfig": {"NetworkMode": "n"}, "NetworkingConfig": {"EndpointsConfig": endpoint}});
        let made: Value = serde_json::from_str(engine.ok("POST", &format!("/containers/create?name={name}"), body.to_string().as_bytes()).split("\r\n\r\n").nth(1).unwrap()).unwrap();
        made["Id"].as_str().unwrap()[..12].to_owned()
    };
    let names = |last: u8| engine.guest.names.lock().unwrap()[&[10, 77, 0, last]].clone();

    let id = make("app", 10);
    engine.ok("POST", "/containers/app/start", b"");
    assert_eq!(names(10), ["app", "service", &id]);
    engine.ok("POST", "/containers/app/rename?name=app-old", b"");
    assert_eq!(names(10), ["app-old", "service", &id]);

    let id = make("app", 11);
    engine.guest.starting.store(true, Ordering::SeqCst);
    std::thread::scope(|s| {
        let start = s.spawn(|| engine.ok("POST", "/containers/app/start", b""));
        wait_until("the start has begun", || engine.guest.logged().last() == Some(&"start"));
        let rename = s.spawn(|| engine.ok("POST", "/containers/app/rename?name=app-new", b""));
        wait_until("it has its new name", || engine.request("GET", "/containers/app-new/json", b"").0 == 200);
        engine.guest.starting.store(false, Ordering::SeqCst);
        start.join().unwrap();
        rename.join().unwrap();
    });
    assert_eq!(names(11), ["app-new", "service", &id]);
}

/// The DNS of an agent from before protocol 22 knows no links: they are lines
/// of /etc/hosts there, as they were. With the next agent, which its
/// containers start again on, they are its DNS's.
#[test]
fn an_older_agents_links_are_in_etc_hosts() {
    let Some(engine) = Engine::start("links-older", ctrs_proto::LINKS_SINCE - 1) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.ok("POST", "/networks/create", br#"{"Name":"n","IPAM":{"Config":[{"Subnet":"10.77.0.0/24"}]}}"#);
    // As `run --link`, Compose and the API alone send them.
    let both = json!(["db:store", "db:db"]);
    for (name, last, host, endpoint) in [("db", 10, json!([]), json!([])), ("run", 11, both.clone(), both.clone()), ("compose", 12, both.clone(), both.clone()), ("host", 13, both.clone(), json!(null)), ("endpoint", 14, json!(null), both)] {
        let endpoint = json!({"n": {"Links": endpoint, "IPAMConfig": {"IPv4Address": format!("10.77.0.{last}")}}});
        let host = json!({"NetworkMode": "n", "Links": host, "RestartPolicy": {"Name": "always"}});
        let body = json!({"Image": format!("{}:1", engine.image("web")), "Hostname": name, "HostConfig": host, "NetworkingConfig": {"EndpointsConfig": endpoint}});
        engine.ok("POST", &format!("/containers/create?name={name}"), body.to_string().as_bytes());
        if name == "run" {
            // As it was: it would be without the name.
            let (status, why) = engine.request("POST", "/containers/run/start", b"");
            assert!(status == 409 && why.contains("Cannot link to a non running container: /db AS /run/store"), "{status} {why}");
            engine.ok("POST", "/containers/db/start", b"");
        }
        if name != "db" {
            engine.ok("POST", &format!("/containers/{name}/start"), b"");
        }
    }
    let lines = |last: u8| engine.guest.hosts.lock().unwrap().get(&[10, 77, 0, last]).map(|l| l.iter().filter(|l| !l.contains("host.docker") && !l.contains("gateway.docker")).cloned().collect::<Vec<_>>());
    let links = |last: u8| engine.guest.links.lock().unwrap().get(&[10, 77, 0, last]).cloned();
    for last in 11..=14 {
        assert_eq!(lines(last).unwrap(), ["10.77.0.10\tstore db db"], "{last}");
    }

    engine.guest.hosts.lock().unwrap().clear();
    engine.guest.links.lock().unwrap().clear();
    engine.guest.protocol.store(ctrs_proto::PROTOCOL, Ordering::SeqCst);
    engine.stop_agent();
    wait_until("they run again", || (10..=14).all(|last| links(last).is_some()));
    for last in 11..=14 {
        assert_eq!((lines(last).unwrap(), links(last).unwrap()), (vec![], ["db:store", "db:db"].map(str::to_owned).to_vec()), "{last}");
    }
}

/// An agent from before protocol 24 ends the connection, and every container,
/// at a message longer than 1 MiB: what does not fit is not sent to it.
#[test]
fn what_is_too_long_for_an_older_agent_is_refused() {
    let Some(engine) = Engine::start("long", ctrs_proto::LONG_FRAMES_SINCE - 1) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let create = |name: &str, kib: usize| {
        let env: Vec<String> = (0..kib / 100).map(|i| format!("A{i}={}", "a".repeat(100 << 10))).collect();
        let body = json!({"Image": format!("{}:1", engine.image("web")), "Env": env, "HostConfig": {"NetworkMode": "none"}});
        engine.ok("POST", &format!("/containers/create?name={name}"), body.to_string().as_bytes());
    };
    create("long", 1500);
    create("fits", 900);
    let boots = engine.guest.boots.load(Ordering::SeqCst);
    let (status, why) = engine.request("POST", "/containers/long/start", b"");
    assert!(status == 500 && why.contains("argument list too long") && why.contains("1.5 MiB") && why.contains("older than this ctrs"), "{status} {why}");
    engine.ok("POST", "/containers/fits/start", b"");
    assert_eq!(engine.guest.boots.load(Ordering::SeqCst), boots, "the agent's connection ended");
}

/// The guest reads a container's processes apart from what else it does: one
/// that maps a file of a dead network folder kept the reader, and with it
/// every container, waiting for good.
#[test]
fn a_top_without_an_answer_holds_up_no_other_request() {
    for (dir, protocol) in [("top", ctrs_proto::PROTOCOL), ("top-older", ctrs_proto::TOP_APART_SINCE - 1)] {
        let Some(engine) = Engine::start(dir, protocol) else { return };
        engine.registry.push("web", &["web"]);
        engine.pull("web");
        let body = json!({"Image": format!("{}:1", engine.image("web")), "HostConfig": {"NetworkMode": "none"}}).to_string();
        engine.ok("POST", "/containers/create?name=c", body.as_bytes());
        engine.ok("POST", "/containers/c/start", b"");
        if protocol < ctrs_proto::TOP_APART_SINCE {
            // It is asked as before, among the other requests.
            let (status, why) = engine.request("GET", "/containers/c/top", b"");
            assert!(status == 500 && why.contains("not in this guest: TopQuery"), "{status} {why}");
            continue;
        }
        engine.guest.filling.store(true, Ordering::SeqCst);
        std::thread::scope(|s| {
            let stuck = s.spawn(|| engine.request("GET", "/containers/c/top?ps_args=never", b""));
            wait_until("the guest is asked", || engine.guest.logged().contains(&"top"));
            let others = (engine.request("GET", "/containers/c/top", b""), engine.request("GET", "/system/df", b""));
            let waits = !stuck.is_finished();
            engine.guest.filling.store(false, Ordering::SeqCst);
            let (status, why) = stuck.join().unwrap();
            assert!(waits && others.0.0 == 200 && others.0.1.contains(r#""Processes":[["7","server"]]"#) && others.1.0 == 200, "{waits} {others:?}");
            assert!(status == 500 && why.contains("ps: no answer"), "{status} {why}");
        });
    }
}

/// A process that waits for a disk or a dead network folder outlasts SIGKILL:
/// a kill and a stop said that it had ended, and the others never answered.
#[test]
fn what_can_not_be_killed_is_an_error() {
    let Some(engine) = Engine::start("unkillable", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let body = json!({"Image": format!("{}:1", engine.image("web")), "HostConfig": {"NetworkMode": "none"}}).to_string();
    engine.ok("POST", "/containers/create?name=c", body.as_bytes());
    engine.ok("POST", "/containers/c/start", b"");
    let started = Instant::now();
    std::thread::scope(|s| {
        for (method, path, prefix) in [
            ("POST", "/containers/c/kill", "cannot kill container: c: "),
            ("POST", "/containers/c/stop?t=0", "cannot stop container: c: "),
            ("POST", "/containers/c/restart?t=0", "Cannot restart container c: "),
            ("DELETE", "/containers/c?force=1", r#"cannot remove container \"c\": could not kill: "#),
        ] {
            let engine = &engine;
            s.spawn(move || {
                let (status, why) = engine.request(method, path, b"");
                assert!(status == 500 && why.contains(&format!("{prefix}tried to kill container, but did not receive an exit event")), "{path}: {status} {why}");
            });
        }
    });
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    assert!(engine.ok("GET", "/containers/c/json", b"").contains(r#""Running":true"#));
}

/// CTRS-268: the look at its files that refuses a container made them.
#[test]
fn a_refused_create_leaves_no_files_in_the_guest() {
    let Some(engine) = Engine::start("refused", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    let body = json!({"Image": format!("{}:1", engine.image("web")), "WorkingDir": "/file", "HostConfig": {"NetworkMode": "none"}}).to_string();
    let (status, answer) = engine.request("POST", "/containers/create?name=c", body.as_bytes());
    assert!(status == 500 && answer.contains("Cannot mkdir: /file is not a directory"), "{answer}");
    let refused = engine.guest.asked.lock().unwrap().clone();
    assert!(!refused.is_empty());
    wait_until("the guest deletes the container's files", || *engine.guest.removed.lock().unwrap() == [refused.as_str()]);
}

/// A container that isn't in `containers.json` is deleted with its data when
/// the engine next starts, so one that can't be written there is not made,
/// nor a volume or network that would be forgotten. A directory in the way of
/// the new file stands for a full disk.
#[test]
fn what_cannot_be_recorded_is_not_made() {
    let Some(engine) = Engine::start("unrecorded", ctrs_proto::PROTOCOL) else { return };
    engine.registry.push("web", &["web"]);
    engine.pull("web");
    engine.create("kept", "web");
    let volumes = engine.ok("GET", "/volumes", b"");
    // Refused for its name, once its anonymous volume is made.
    let taken = json!({"Image": format!("{}:1", engine.image("web")), "Volumes": {"/data": {}}, "HostConfig": {"NetworkMode": "none"}}).to_string();
    assert_eq!(engine.request("POST", "/containers/create?name=kept", taken.as_bytes()).0, 409);
    assert!(volumes.contains(r#""Volumes":[]"#) && engine.ok("GET", "/volumes", b"").contains(r#""Volumes":[]"#), "{volumes}");
    let blocked = ["containers", "volumes", "networks"].map(|records| engine.dir.join(format!("data/{records}.json.tmp")));
    for tmp in &blocked {
        std::fs::create_dir(tmp).unwrap();
    }
    let container = json!({"Image": format!("{}:1", engine.image("web")), "HostConfig": {"NetworkMode": "none"}}).to_string();
    let asks = [
        ("/containers/create?name=new", container.as_str(), "saving the container failed"),
        ("/containers/kept/rename?name=new", "", "saving the new name failed"),
        ("/volumes/create", r#"{"Name": "new"}"#, "saving the volume failed"),
        ("/networks/create", r#"{"Name": "new"}"#, "saving the network failed"),
    ];
    for (path, body, why) in asks {
        let (status, answer) = engine.request("POST", path, body.as_bytes());
        assert!(status == 500 && answer.contains(why), "{path}: {answer}");
    }
    for list in ["/containers/json?all=1", "/volumes", "/networks"] {
        let listed = engine.ok("GET", list, b"");
        assert!(!listed.contains(r#""new""#) && !listed.contains(r#""/new""#), "{listed}");
    }
    assert!(engine.ok("GET", "/containers/json?all=1", b"").contains(r#""/kept""#));
    for tmp in &blocked {
        std::fs::remove_dir(tmp).unwrap();
    }
    // The names are free, and each is recorded now.
    for (path, body, _) in [&asks[0], &asks[2], &asks[3]] {
        engine.ok("POST", path, body.as_bytes());
    }
    for tmp in blocked {
        assert!(std::fs::read_to_string(tmp.with_extension("")).unwrap().contains(r#""new""#), "{}", tmp.display());
    }
}
