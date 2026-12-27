//! Pulls on a network that lets only a proxy out. The real daemon, driven
//! through its API, has its proxy variables name one in this process, which
//! passes two registries on over plain HTTP, a mirror of Docker Hub and a
//! private one that asks for a login, and refuses every tunnel. There is no
//! guest agent, so a pull ends once its layers are here.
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

/// `me:se@cret`, at the proxy and at the private registry.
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
        const INDEX: &str = "application/vnd.oci.image.index.v1+json";
        let index = json!({"schemaVersion": 2, "manifests": [{"digest": digest(b"x"), "platform": {"architecture": "arm", "os": "linux", "variant": "v7"}}, {"digest": digest(b"y")}]});
        files.insert("/v2/library/hub/manifests/many".into(), (INDEX, index.to_string().into_bytes()));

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
        let login = head.iter().any(|l| l.eq_ignore_ascii_case(&format!("authorization: {LOGIN}")));
        if target.starts_with("http://nas.example:5000/") && !login {
            assert!(!head.iter().any(|l| l.to_ascii_lowercase().starts_with("authorization:")), "{head:?}");
            let _ = conn.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"nas\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return;
        }
        let path = ["http://mirror.example", "http://nas.example:5000"].iter().find_map(|at| target.strip_prefix(at));
        let (status, media_type, body) = match path.and_then(|path| self.files.get(path)) {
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
        self.request_with(method, path, "")
    }

    /// With more header lines, each with its line end.
    fn request_with(&self, method: &str, path: &str, headers: &str) -> String {
        let mut conn = UnixStream::connect(self.dir.join("docker.sock")).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        write!(conn, "{method} {path} HTTP/1.1\r\nHost: ctrs\r\nConnection: close\r\nContent-Length: 0\r\n{headers}\r\n").unwrap();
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
    let log = engine.log();
    let failed = log.lines().find(|l| l.contains("request failed")).unwrap_or_default();
    assert!(failed.contains("method=POST path=/images/create ") && failed.contains("registry.example"), "it names no request: {log}");

    let direct = engine.request("POST", "/images/create?fromImage=registry.internal.invalid/app&tag=1");
    assert!(direct.contains("lookup registry.internal.invalid"), "{direct}");
    assert_eq!(proxy.take(), [""; 0], "NO_PROXY names this one");

    let info = engine.request("GET", "/info");
    assert!(info.contains(&format!(r#""HttpsProxy":"http://xxxxx:xxxxx@127.0.0.1:{port}""#)) && !info.contains("cret"), "{info}");
}

/// docker-py's `images.get_registry_data` got `page not found`.
#[test]
fn a_registry_says_what_it_has_under_a_name() {
    let (proxy, port) = Proxy::start();
    let url = format!("http://me:se%40cret@127.0.0.1:{port}");
    let engine = Engine::start("by-proxy-told", &[("HTTPS_PROXY", &url), ("HTTP_PROXY", &url), ("CTRS_REGISTRY_MIRRORS", "http://mirror.example")]);
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let bytes = &proxy.files["/v2/library/hub/manifests/1"].1;
    let index = &proxy.files["/v2/library/hub/manifests/many"].1;
    for (name, media_type, bytes, platforms) in [
        ("hub:1".to_owned(), "application/vnd.oci.image.manifest.v1+json", bytes, json!([{"architecture": arch, "os": "linux"}])),
        (format!("docker.io/library/hub@{}", digest(bytes)), "application/vnd.oci.image.manifest.v1+json", bytes, json!([{"architecture": arch, "os": "linux"}])),
        ("hub:many".to_owned(), "application/vnd.oci.image.index.v1+json", index, json!([{"architecture": "arm", "os": "linux", "variant": "v7"}, {"architecture": "", "os": ""}])),
    ] {
        let told = engine.request("GET", &format!("/v1.47/distribution/{name}/json"));
        let (head, body) = told.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 "), "{name}: {told}\n{}", engine.log());
        let expected = json!({"Descriptor": {"mediaType": media_type, "digest": digest(bytes), "size": bytes.len()}, "Platforms": platforms});
        assert_eq!(serde_json::from_str::<serde_json::Value>(body).unwrap(), expected, "{name}");
    }
    let gone = engine.request("GET", "/distribution/hub:gone/json");
    // The mirror has none, and Docker Hub is not to be reached.
    assert!(!gone.starts_with("HTTP/1.1 200 ") && gone.contains("message"), "{gone}");
    for (name, status, why) in [("Hub", 400, "must be lowercase"), (&"a".repeat(64), 500, "no manifest found for full image ID")] {
        let refused = engine.request("GET", &format!("/distribution/{name}/json"));
        assert!(refused.starts_with(&format!("HTTP/1.1 {status} ")) && refused.contains(why), "{refused}");
    }
}

#[test]
fn only_a_registry_that_is_set_as_insecure_is_asked_over_plain_http() {
    let (proxy, port) = Proxy::start();
    let url = format!("http://me:se%40cret@127.0.0.1:{port}");
    let env = [("HTTPS_PROXY", url.as_str()), ("HTTP_PROXY", &url), ("CTRS_INSECURE_REGISTRIES", "nas.example:5000, 10.0.0.0/8")];
    // {"username":"me","password":"se@cret"}
    let login = "X-Registry-Auth: eyJ1c2VybmFtZSI6Im1lIiwicGFzc3dvcmQiOiJzZUBjcmV0In0=\r\n";
    let pull = |engine: &Engine, name: &str| engine.request_with("POST", &format!("/images/create?fromImage={name}/library/hub&tag=1"), login);

    for (name, set) in [("by-proxy-unset", &env[..2]), ("by-proxy-other", &env[..])] {
        let engine = Engine::start(name, set);
        for registry in ["nas.example:5001", "nas.example", "docker.io"].into_iter().chain((set.len() < 3).then_some("nas.example:5000")) {
            let refused = pull(&engine, registry);
            assert!(refused.contains("Not On The List"), "{refused}");
            let seen = proxy.take();
            assert!(!seen.is_empty() && seen.iter().all(|r| r.starts_with("CONNECT ")), "{registry}: {seen:?}");
        }
    }

    let engine = Engine::start("by-proxy-set", &env);
    let pulled = pull(&engine, "nas.example:5000");
    assert!(pulled.contains("Download complete"), "{pulled}\n{}", engine.log());
    let seen = proxy.take();
    assert_eq!(seen[0], "CONNECT nas.example:5000", "over TLS first");
    assert!(seen[1..].iter().all(|r| r.starts_with("GET http://nas.example:5000/v2/library/hub/")), "{seen:?}");

    let info = engine.request("GET", "/info");
    let named = r#""nas.example:5000":{"Mirrors":[],"Name":"nas.example:5000","Official":false,"Secure":false}"#;
    assert!(info.contains(named) && info.contains(r#""InsecureRegistryCIDRs":["10.0.0.0/8","::1/128","127.0.0.0/8"]"#), "{info}");
}
