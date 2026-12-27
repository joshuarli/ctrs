//! Pulls on a network that lets only a proxy out. The real daemon, driven
//! through its API, has its proxy variables name one in this process, which
//! passes a plain mirror of Docker Hub on and refuses every tunnel. There is
//! no guest agent, so a pull ends once its layers are here.
//!
//! The daemon keeps its agent's sockets in /run, so this needs root.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::Digest as _;

/// `me:se@cret`
const LOGIN: &str = "Basic bWU6c2VAY3JldA==";

fn digest(bytes: &[u8]) -> String {
    let hash = sha2::Sha256::digest(bytes);
    format!("sha256:{}", hash.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

struct Proxy {
    /// What the mirror behind it has, by path.
    files: HashMap<String, (&'static str, Vec<u8>)>,
    /// Each request's method and target, in order.
    seen: Mutex<Vec<String>>,
}

impl Proxy {
    fn start() -> (Arc<Proxy>, u16) {
        let mut tar = tar::Builder::new(Vec::new());
        let mut head = tar::Header::new_gnu();
        head.set_size(2);
        head.set_mode(0o644);
        tar.append_data(&mut head, "file", &b"hi"[..]).unwrap();
        let layer = tar.into_inner().unwrap();
        let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
        let config = json!({"architecture": arch, "os": "linux", "config": {"Cmd": ["/file"]}, "rootfs": {"type": "layers", "diff_ids": [digest(&layer)]}}).to_string().into_bytes();
        let mut files = HashMap::new();
        let mut blob = |media_type: &'static str, bytes: Vec<u8>| {
            let named = json!({"mediaType": media_type, "digest": digest(&bytes), "size": bytes.len()});
            files.insert(format!("/v2/library/hub/blobs/{}", digest(&bytes)), (media_type, bytes));
            named
        };
        let (config, layer) = (blob("application/vnd.oci.image.config.v1+json", config), blob("application/vnd.oci.image.layer.v1.tar", layer));
        const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
        let manifest = json!({"schemaVersion": 2, "mediaType": MANIFEST, "config": config, "layers": [layer]}).to_string().into_bytes();
        files.insert(format!("/v2/library/hub/manifests/{}", digest(&manifest)), (MANIFEST, manifest.clone()));
        files.insert("/v2/library/hub/manifests/1".into(), (MANIFEST, manifest));

        let proxy = Arc::new(Proxy { files, seen: Mutex::default() });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let serving = proxy.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let proxy = serving.clone();
                std::thread::spawn(move || proxy.answer(conn));
            }
        });
        (proxy, port)
    }

    fn answer(&self, mut conn: TcpStream) {
        let head: Vec<String> = BufReader::new(conn.try_clone().unwrap()).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
        let mut words = head[0].split(' ');
        let (method, target) = (words.next().unwrap(), words.next().unwrap());
        assert!(head.iter().any(|l| l.eq_ignore_ascii_case(&format!("proxy-authorization: {LOGIN}"))), "{head:?}");
        self.seen.lock().unwrap().push(format!("{method} {target}"));
        if method == "CONNECT" {
            let _ = conn.write_all(b"HTTP/1.1 403 Not On The List\r\nContent-Length: 0\r\n\r\n");
            return;
        }
        let (status, media_type, body) = match target.strip_prefix("http://mirror.example").and_then(|path| self.files.get(path)) {
            Some((media_type, body)) => ("200 OK", *media_type, body.as_slice()),
            None => ("404 Not Found", "application/json", &b"{}"[..]),
        };
        let _ = write!(conn, "HTTP/1.1 {status}\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nDocker-Content-Digest: {}\r\nConnection: close\r\n\r\n", body.len(), digest(body));
        if method != "HEAD" {
            let _ = conn.write_all(body);
        }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

struct Engine {
    daemon: Child,
    dir: PathBuf,
}

impl Engine {
    fn start(name: &str, env: &[(&str, &str)]) -> Engine {
        let dir = std::env::temp_dir().join(format!("ctrs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_ctrs"))
            .arg("daemon")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", &dir)
            .env("CTRS_STATE_DIR", dir.join("state"))
            .env("CTRS_DATA_DIR", dir.join("data"))
            .env("CTRS_SOCKET", dir.join("docker.sock"))
            .env("CTRS_AGENT", "/bin/false")
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap())
            .spawn()
            .unwrap();
        let engine = Engine { daemon, dir };
        let until = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(engine.dir.join("docker.sock")).is_err() {
            assert!(Instant::now() < until, "the daemon does not listen: {}", engine.log());
            std::thread::sleep(Duration::from_millis(10));
        }
        engine
    }

    fn request(&self, method: &str, path: &str) -> String {
        let mut conn = UnixStream::connect(self.dir.join("docker.sock")).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        write!(conn, "{method} {path} HTTP/1.1\r\nHost: ctrs\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
        let mut answer = String::new();
        conn.read_to_string(&mut answer).unwrap();
        answer
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_pull_goes_through_the_proxy_that_is_set() {
    let (proxy, port) = Proxy::start();
    let url = format!("http://me:se%40cret@127.0.0.1:{port}");
    let engine = Engine::start("by-proxy", &[("HTTPS_PROXY", &url), ("HTTP_PROXY", &url), ("NO_PROXY", ".internal.invalid"), ("CTRS_REGISTRY_MIRRORS", "http://mirror.example")]);

    let pulled = engine.request("POST", "/images/create?fromImage=hub&tag=1");
    assert!(pulled.contains("Download complete"), "{pulled}\n{}", engine.log());
    let seen = proxy.take();
    assert!(seen.len() >= 3 && seen.iter().all(|r| r.starts_with("GET http://mirror.example/v2/library/hub/")), "{seen:?}");

    let refused = engine.request("POST", "/images/create?fromImage=registry.example:5443/app&tag=1");
    assert!(refused.contains("Not On The List"), "{refused}");
    let seen = proxy.take();
    assert!(!seen.is_empty() && seen.iter().all(|r| r == "CONNECT registry.example:5443"), "{seen:?}");

    let direct = engine.request("POST", "/images/create?fromImage=registry.internal.invalid/app&tag=1");
    assert!(direct.contains("lookup registry.internal.invalid"), "{direct}");
    assert_eq!(proxy.take(), [""; 0], "NO_PROXY names this one");

    let info = engine.request("GET", "/info");
    assert!(info.contains(&format!(r#""HttpsProxy":"http://xxxxx:xxxxx@127.0.0.1:{port}""#)) && !info.contains("cret"), "{info}");
}
