//! `ctrs client` against a fake engine on a Unix socket: no engine, no
//! network and no Docker CLI. Expected text is Docker CLI 29.10.0's for the
//! same responses (captured with the pinned CLI against the same fake
//! answers), with `docker` read as `ctrs client`.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

/// One request as the fake engine saw it.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

/// An answer: raw bytes written in pieces, with a pause between pieces so
/// the client sees fragmented reads, and the connection then held open
/// for `hold`.
struct Answer {
    pieces: Vec<Vec<u8>>,
    hold: Duration,
}

impl Answer {
    fn raw(bytes: &[u8]) -> Self {
        Answer { pieces: vec![bytes.to_vec()], hold: Duration::ZERO }
    }

    /// `bytes`, then nothing more while the client waits for the rest.
    fn stalled(bytes: &[u8]) -> Self {
        Answer { pieces: vec![bytes.to_vec()], hold: Duration::from_secs(30) }
    }

    fn json(status: &str, body: &str) -> Self {
        Answer::raw(format!("HTTP/1.1 {status}\r\nApi-Version: 1.47\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
    }

    /// A chunked body, cut into pieces at awkward places.
    fn chunked(body: &str) -> Self {
        let mut wire = b"HTTP/1.1 200 OK\r\nApi-Version: 1.47\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for part in body.as_bytes().chunks(7) {
            wire.extend_from_slice(format!("{:x};ext=1\r\n", part.len()).as_bytes());
            wire.extend_from_slice(part);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\nTrailer: x\r\n\r\n");
        Answer { pieces: wire.chunks(5).map(<[u8]>::to_vec).collect(), hold: Duration::ZERO }
    }
}

type Respond = dyn Fn(&Seen) -> Answer + Send + Sync;

struct FakeEngine {
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ctrs-co-{}-{}-{tag}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A socket path short enough for `sun_path` on macOS (104 bytes).
fn socket_path(tag: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/ctrs-co-{}-{}-{tag}.sock", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

impl FakeEngine {
    fn start(respond: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Self {
        let socket = socket_path("engine");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let respond: Arc<Respond> = Arc::new(respond);
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (log, respond) = (Arc::clone(&log), Arc::clone(&respond));
                std::thread::spawn(move || serve(stream, &log, &*respond));
            }
        });
        FakeEngine { socket, seen }
    }

    fn host(&self) -> String {
        format!("unix://{}", self.socket.display())
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn targets(&self) -> Vec<String> {
        self.seen().into_iter().map(|s| format!("{} {}", s.method, s.target)).collect()
    }
}

impl Drop for FakeEngine {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn serve(stream: UnixStream, log: &Mutex<Vec<Seen>>, respond: &Respond) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
        let mut headers = Vec::new();
        let mut length = 0;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse().unwrap_or(0);
                }
                headers.push((k.to_owned(), v.trim().to_owned()));
            }
        }
        let mut body = vec![0; length];
        let _ = reader.read_exact(&mut body);
        let seen = Seen { method, target, headers };
        log.lock().unwrap().push(seen.clone());
        let answer = respond(&seen);
        for piece in answer.pieces {
            if writer.write_all(&piece).is_err() {
                return;
            }
            let _ = writer.flush();
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(answer.hold);
        if seen.target.ends_with("/_ping") {
            continue;
        }
        let _ = writer.shutdown(std::net::Shutdown::Both);
        return;
    }
}

/// The ping every client sends first: HEAD with no body.
fn ping(api: &str) -> Answer {
    Answer::raw(format!("HTTP/1.1 200 OK\r\nApi-Version: {api}\r\nOstype: linux\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\n\r\n").as_bytes())
}

/// Runs `ctrs client ARGS` with an empty environment plus `env`.
fn client(args: &[&str], env: &[(&str, &str)]) -> Output {
    client_from(Path::new(env!("CARGO_BIN_EXE_ctrs")), args, env)
}

fn client_from(binary: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let home = scratch("home");
    let mut cmd = Command::new(binary);
    cmd.arg("client").args(args).env_clear().env("HOME", &home).env("CTRS_SOCKET", "/nonexistent/ctrs-default.sock").env("DOCKER_CONFIG", home.join("docker-config"));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn assert_exit(out: &Output, code: i32) {
    assert_eq!(out.status.code(), Some(code), "stdout: {}\nstderr: {}", text(&out.stdout), text(&out.stderr));
}

const VERSION_BODY: &str = r#"{"Platform":{"Name":"Docker Engine - Community"},"Components":[{"Name":"Engine","Version":"29.5.2","Details":{"ApiVersion":"1.54","Arch":"arm64","BuildTime":"2026-10-01T10:20:30.000000000+00:00","Experimental":"false","GitCommit":"abc1234","GoVersion":"go1.25.4","KernelVersion":"6.12.0","MinAPIVersion":"1.40","Os":"linux"}},{"Name":"containerd","Version":"v2.2.0","Details":{"GitCommit":"1234567"}}],"Version":"29.5.2","ApiVersion":"1.54","MinAPIVersion":"1.40","GitCommit":"abc1234","GoVersion":"go1.25.4","Os":"linux","Arch":"arm64","KernelVersion":"6.12.0","BuildTime":"2026-10-01T10:20:30.000000000+00:00"}"#;

fn version_engine(api: &'static str, answer: fn() -> Answer) -> FakeEngine {
    FakeEngine::start(move |seen| if seen.target == "/_ping" { ping(api) } else { answer() })
}

#[test]
fn help_is_offline_and_reaches_the_right_stream() {
    let out = client(&["--help"], &[]);
    assert_exit(&out, 0);
    assert!(out.stderr.is_empty());
    let help = text(&out.stdout);
    assert!(help.starts_with("Usage:  ctrs client [OPTIONS] COMMAND\n"), "{help}");
    assert!(help.contains("\n  version     Show the Docker version information\n"));
    assert!(help.contains("Not implemented yet"));
    let bare = client(&[], &[]);
    assert_exit(&bare, 0);
    assert!(bare.stdout.is_empty());
    assert_eq!(text(&bare.stderr), help);
    let out = client(&["help", "version"], &[]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).starts_with("Usage:  ctrs client version [OPTIONS]\n\nShow the Docker version information\n\nOptions:\n  -f, --format string"));
    let out = client(&["version", "-h"], &[]);
    assert!(text(&out.stdout).starts_with("Flag shorthand -h has been deprecated, use --help\nUsage:  ctrs client version [OPTIONS]\n"));
    let out = client(&["help", "bogus"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "unknown help topic: bogus\n");
}

#[test]
fn version_names_the_source_revision_as_dockers_git_commit() {
    let git = Command::new("git").args(["rev-parse", "--short", "HEAD"]).current_dir(env!("CARGO_MANIFEST_DIR")).output().unwrap();
    let revision = std::env::var("CTRS_GIT_COMMIT").unwrap_or_else(|_| if git.status.success() { text(&git.stdout).trim().to_owned() } else { String::new() });
    for flag in ["--version", "-v"] {
        let out = client(&[flag], &[]);
        assert_exit(&out, 0);
        assert_eq!(text(&out.stdout), format!("ctrs client version {}, build {revision}\n", env!("CARGO_PKG_VERSION")), "Docker prints `Docker version VERSION, build GITCOMMIT`");
    }
    let out = client(&["-H", "unix:///nonexistent/x.sock", "version", "--format", "{{.Client.GitCommit}}|{{json .Client}}"], &[]);
    assert_exit(&out, 1);
    let json = format!(r#""DefaultAPIVersion":"1.57","GitCommit":"{revision}","Os":"#);
    assert!(text(&out.stdout).starts_with(&format!("{revision}|")) && text(&out.stdout).contains(&json), "{}", text(&out.stdout));
    let out = client(&["-H", "unix:///nonexistent/x.sock", "version"], &[]);
    assert!(text(&out.stdout).contains(&format!("\n Git commit:        {revision}\n OS/Arch:")), "{}", text(&out.stdout));
}

#[test]
fn flag_boundaries_keep_command_arguments() {
    let out = client(&["run", "alpine", "--help"], &[]);
    assert_exit(&out, 1);
    assert!(out.stdout.is_empty(), "run IMAGE --help must not print help");
    assert_eq!(text(&out.stderr), "failed to connect to the docker API at unix:///nonexistent/ctrs-default.sock; check if the path is correct and if the daemon is running: dial unix /nonexistent/ctrs-default.sock: connect: no such file or directory\n", "--help after the image goes to the container, so the engine is asked");
    let out = client(&["--", "version", "--help"], &[]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).starts_with("Usage:  ctrs client version [OPTIONS]"));
    let out = client(&["version", "--", "--help"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "ctrs client: 'ctrs client version' accepts no arguments\n\nUsage:  ctrs client version [OPTIONS]\n\nRun 'ctrs client version --help' for more information\n");
    let out = client(&["--bogus", "version"], &[]);
    assert_exit(&out, 125);
    assert_eq!(text(&out.stderr), "unknown flag: --bogus\n\nUsage:  ctrs client [OPTIONS] COMMAND [ARG...]\n\nRun 'ctrs client --help' for more information\n");
    let out = client(&["version", "--bogus"], &[]);
    assert_exit(&out, 125);
    assert_eq!(text(&out.stderr), "unknown flag: --bogus\n\nUsage:  ctrs client version [OPTIONS]\n\nRun 'ctrs client version --help' for more information\n");
    let out = client(&["bogus"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "ctrs client: unknown command: ctrs client bogus\n\nRun 'ctrs client --help' for more information\n");
    let out = client(&["container", "bogus"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "ctrs client: unknown command: ctrs client container bogus\n\nUsage:  ctrs client container\n\nRun 'ctrs client container --help' for more information\n");
}

#[test]
fn missing_and_refused_sockets_fail_with_dockers_words() {
    let out = client(&["-H", "unix:///nonexistent/x.sock", "version"], &[]);
    assert_exit(&out, 1);
    assert!(text(&out.stdout).starts_with("Client: ctrs\n Version:           "));
    assert_eq!(text(&out.stderr), "failed to connect to the docker API at unix:///nonexistent/x.sock; check if the path is correct and if the daemon is running: dial unix /nonexistent/x.sock: connect: no such file or directory\n");
    let out = client(&["version"], &[]);
    assert_exit(&out, 1);
    assert!(text(&out.stderr).starts_with("failed to connect to the docker API at unix:///nonexistent/ctrs-default.sock;"), "the ctrs socket is the default: {}", text(&out.stderr));
    let refused = socket_path("refused");
    drop(UnixListener::bind(&refused).unwrap());
    let host = format!("unix://{}", refused.display());
    let out = client(&["version"], &[("DOCKER_HOST", &host)]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), format!("Cannot connect to the Docker daemon at {host}. Is the docker daemon running?\n"));
    let _ = std::fs::remove_file(&refused);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let host = format!("tcp://{closed}");
    let out = client(&["-H", &host, "version", "--format", "{{.Server.Version}}"], &[]);
    assert_exit(&out, 1);
    assert_eq!((text(&out.stdout), text(&out.stderr)), ("\n".to_owned(), format!("Cannot connect to the Docker daemon at {host}. Is the docker daemon running?\n")), "a refused TCP port reads as Docker's");
    let out = client(&["-H", "unix:///a.sock", "--context", "x", "version"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "conflicting options: cannot specify both --host and --context\n");
}

/// What Docker CLI 29.10.0 printed for `login` when the engine gave no
/// answer: it checks the credentials with the registry itself, over HTTPS
/// alone even for a loopback registry, and logs each endpoint that failed.
/// An engine that answers decides the login itself.
#[test]
fn login_without_an_engine_answer_asks_the_registry_itself() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let plain_port = plain.local_addr().unwrap().port();
    let refusal = |port: u16, cause: &str| {
        let error = format!("Get \"https://127.0.0.1:{port}/v2/\": {cause}");
        let logged = format!("time=\"<time>\" level=info msg=\"Error logging in to endpoint, trying next endpoint\" endpoint=\"{{https://127.0.0.1:{port} 0xc000010000}}\" error={error:?}");
        format!("WARNING! Using --password via the CLI is insecure. Use --password-stdin.\n{logged}\n{error}\n")
    };
    let clock = |stderr: &[u8]| text(stderr).lines().map(|l| if l.starts_with("time=\"") { format!("time=\"<time>\"{}", &l[l.find(" level=").unwrap()..]) } else { l.to_owned() }).map(|l| l + "\n").collect::<String>();
    let login = |engine: &str, port: u16| client(&["-H", engine, "login", "-u", "c11", "-p", "pw", &format!("127.0.0.1:{port}")], &[]);
    let not_http = version_engine("1.47", || Answer::raw(b"NOT HTTP\r\n\r\n"));
    let refused = format!("dial tcp 127.0.0.1:{closed}: connect: connection refused");
    for (engine, port, cause) in [("unix:///nonexistent/x.sock".to_owned(), closed, refused.clone()), (not_http.host(), closed, refused)] {
        let out = login(&engine, port);
        assert_exit(&out, 1);
        assert_eq!((text(&out.stdout), clock(&out.stderr)), (String::new(), refusal(port, &cause)), "{engine} to port {port}");
    }
    let out = std::thread::scope(|s| {
        let run = s.spawn(|| login("unix:///nonexistent/x.sock", plain_port));
        answer_handshake(plain, PLAIN_HTTP_ANSWER);
        run.join().unwrap()
    });
    assert_exit(&out, 1);
    assert_eq!((text(&out.stdout), clock(&out.stderr)), (String::new(), refusal(plain_port, "http: server gave HTTP response to HTTPS client")), "a plain HTTP registry");
    // Neither TLS nor HTTP: Go's `crypto/tls` fails the handshake, and `net/http` words it
    // as an HTTP response only when the record header reads `HTTP/` (CTRS-150).
    let garbage = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let garbage_port = garbage.local_addr().unwrap().port();
    let out = std::thread::scope(|s| {
        let run = s.spawn(|| login("unix:///nonexistent/x.sock", garbage_port));
        answer_handshake(garbage, b"<html>an HTTP/0.9 style error page</html>\r\n");
        run.join().unwrap()
    });
    assert_exit(&out, 1);
    assert_eq!((text(&out.stdout), clock(&out.stderr)), (String::new(), refusal(garbage_port, "tls: first record does not look like a TLS handshake")), "a registry answering neither TLS nor HTTP");
    let refuses = version_engine("1.47", || Answer::json("401 Unauthorized", r#"{"message":"login attempt to http://127.0.0.1:9/v2/ failed with status: 401 Unauthorized"}"#));
    let out = client(&["-H", &refuses.host(), "login", "-u", "c11", "-p", "pw", &format!("127.0.0.1:{closed}")], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "WARNING! Using --password via the CLI is insecure. Use --password-stdin.\nError response from daemon: login attempt to http://127.0.0.1:9/v2/ failed with status: 401 Unauthorized\n");
}

/// An upload the engine refuses before it has read all of it: the client
/// must show the engine's answer, as Docker's client does, not the failed
/// write that follows it (CTRS-199). ctrs's engine answers `load --platform`
/// with an error as soon as it reads the query and closes.
#[test]
fn a_refused_upload_prints_the_engines_answer_not_the_coming_broken_pipe() {
    const REFUSAL: &str = r#"{"message":"error while loading image: requested platform linux/amd64 is not in the archive"}"#;
    fn refused() -> Answer {
        Answer::json("400 Bad Request", REFUSAL)
    }
    let engine = version_engine("1.54", refused);
    let dir = scratch("load");
    let archive = dir.join("image.tar");
    // More than the sockets between the client and the engine hold, so the
    // upload is still being written when the engine's answer comes back.
    std::fs::write(&archive, vec![0u8; 8 << 20]).unwrap();
    let out = client(&["-H", &engine.host(), "load", "--platform", "linux/amd64", "-i", archive.to_str().unwrap()], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "Error response from daemon: error while loading image: requested platform linux/amd64 is not in the archive\n");
    assert_eq!(engine.targets().iter().filter(|t| t.contains("/images/load")).count(), 1, "the upload is offered once");
    let _ = std::fs::remove_dir_all(&dir);
}

const PLAIN_HTTP_ANSWER: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n400 Bad Request";

fn answer_handshake(listener: std::net::TcpListener, answer: &[u8]) {
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("the client never reached the registry: {e}"),
        }
    };
    drop(listener);
    stream.set_nonblocking(false).unwrap();
    let mut buf = [0; 4096];
    assert!(stream.read(&mut buf).unwrap() > 0);
    stream.write_all(answer).unwrap();
}

/// What Docker CLI 29.10.0 printed for socket paths at and past the
/// platform's `sun_path` (104 bytes on macOS, 108 on Linux).
#[test]
fn socket_paths_too_long_fail_with_dockers_words() {
    let limit = if cfg!(target_os = "macos") { 104 } else { 108 };
    let path = |len: usize| format!("/nonexistent/{}.sock", "b".repeat(len - "/nonexistent/.sock".len()));
    let (full, over) = (path(limit), path(limit + 1));
    let too_long = format!("Failed to initialize: unix socket path {over:?} is too long\n");
    for args in [&["ps"][..], &["info"], &["info", "--format", "{{.ServerVersion}}"], &["version"], &["system", "dial-stdio"]] {
        let host = format!("unix://{over}");
        for (argv, env) in [([&["-H", host.as_str()][..], args].concat(), vec![]), (args.to_vec(), vec![("DOCKER_HOST", host.as_str())])] {
            let out = client(&argv, &env);
            assert_exit(&out, 1);
            assert_eq!((text(&out.stdout), text(&out.stderr)), (String::new(), too_long.clone()), "{argv:?} {env:?}: the client is refused before anything is printed");
        }
    }
    let out = client(&["-H", &format!("unix://{over}"), "info", "--format", "{{.ClientInfo.Version}}"], &[]);
    assert_exit(&out, 0);
    let out = client(&["-H", &format!("unix://{full}"), "system", "dial-stdio"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), format!("failed to open the raw stream connection: dial unix {full}: connect: invalid argument\n"), "Go's dial refuses a path that fills sun_path");
    let out = client(&["-H", &format!("unix://{full}"), "ps"], &[]);
    assert_eq!(text(&out.stderr), format!("Cannot connect to the Docker daemon at unix://{full}. Is the docker daemon running?\n"));
    let out = client(&["-H", &format!("unix://{over}"), "ps"], &[("DOCKER_CUSTOM_HEADERS", "bad"), ("DOCKER_API_VERSION", "x")]);
    assert_eq!(text(&out.stderr), "Failed to initialize: failed to set custom headers from DOCKER_CUSTOM_HEADERS environment variable: missing \"=\" in key=value pair: 'bad'\n");
    let out = client(&["-H", &format!("unix://{over}"), "ps"], &[("DOCKER_API_VERSION", "x")]);
    assert_eq!(text(&out.stderr), too_long, "the socket path is checked before the API version");
    let out = client(&["-H", "unix:///nonexistent/x.sock", "ps"], &[("DOCKER_API_VERSION", "x"), ("DOCKER_CUSTOM_HEADERS", "bad")]);
    assert!(text(&out.stderr).contains("DOCKER_CUSTOM_HEADERS"), "custom headers are read before the API version: {}", text(&out.stderr));
}

#[test]
fn api_version_negotiates_down_and_honors_the_override() {
    let engine = version_engine("1.47", || Answer::json("200 OK", VERSION_BODY));
    let out = client(&["-H", &engine.host(), "version"], &[]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).contains("\n API version:       1.47 (downgraded from 1.57)\n"), "{}", text(&out.stdout));
    let out = client(&["-H", &engine.host(), "version"], &[("DOCKER_API_VERSION", "1.99")]);
    assert_exit(&out, 0);
    let out = client(&["-H", &engine.host(), "version"], &[("DOCKER_API_VERSION", "v1.45")]);
    assert_exit(&out, 0);
    assert_eq!(engine.targets(), ["HEAD /_ping", "GET /v1.47/version", "HEAD /_ping", "GET /v1.47/version", "HEAD /_ping", "GET /v1.45/version"]);
    let seen = engine.seen();
    let host_header = seen[1].headers.iter().find(|(k, _)| k == "Host").map(|(_, v)| v.as_str());
    assert_eq!(host_header, Some("api.moby.localhost"));
    let out = client(&["-H", &engine.host(), "version"], &[("DOCKER_API_VERSION", "abc")]);
    assert_exit(&out, 1);
    assert!(out.stdout.is_empty());
    assert_eq!(text(&out.stderr), "Failed to initialize: invalid API version (abc): must be formatted <major>.<minor>\n");
    let old = version_engine("1.24", || Answer::json("200 OK", VERSION_BODY));
    let out = client(&["-H", &old.host(), "version"], &[]);
    assert_exit(&out, 0);
    assert_eq!(old.targets(), ["HEAD /_ping", "HEAD /_ping", "GET /v1.57/version"], "a server below 1.40 is not negotiated with");
}

#[test]
fn version_renders_fragmented_chunked_answers() {
    let engine = version_engine("1.54", || Answer::chunked(VERSION_BODY));
    let out = client(&["-H", &engine.host(), "version"], &[]);
    assert_exit(&out, 0);
    let stdout = text(&out.stdout);
    let server = stdout.split_once("\n\n").map(|(_, s)| s).unwrap();
    assert_eq!(server, "Server: Docker Engine - Community\n Engine:\n  Version:          29.5.2\n  API version:      1.54 (minimum version 1.40)\n  Go version:       go1.25.4\n  Git commit:       abc1234\n  Built:            Thu Oct  1 10:20:30 2026\n  OS/Arch:          linux/arm64\n  Experimental:     false\n containerd:\n  Version:          v2.2.0\n  GitCommit:        1234567\n");
    assert!(stdout.contains("\n API version:       1.54 (downgraded from 1.57)\n"));
}

/// ctrs's own field of `/system/df` (CTRS-264) changes nothing of Docker's
/// output: the volumes in it are named on stderr, beside the default table
/// only.
#[test]
fn system_df_warns_of_volume_data_left_behind() {
    let df = |left: &'static str| {
        FakeEngine::start(move |r| match r.target.as_str() {
            "/_ping" => ping("1.47"),
            _ => Answer::json("200 OK", &format!(r#"{{"LayersSize":0,"Images":[],"Containers":[],"Volumes":[],"BuildCache":[]{left}}}"#)),
        })
    };
    let run = |engine: &FakeEngine, args: &[&str]| {
        let out = client(&[&["-H", &engine.host(), "system", "df"], args].concat(), &[]);
        assert_exit(&out, 0);
        (text(&out.stdout), text(&out.stderr))
    };
    let (none, some) = (df(""), df(r#","LeftBehindVolumes":[{"Name":"pgdata","Mountpoint":"/x","Size":68800000000},{"Name":"new","Mountpoint":"/y","Size":-1}]"#));
    let warning = "WARNING: volume data left behind: pgdata (68.8GB)\nWARNING: volume data may be left behind: new (not measured)\n";
    for (args, stderr) in [(&[][..], warning), (&["-v"], warning), (&["--format", "json"], "")] {
        let (plain, silent) = run(&none, args);
        assert_eq!(silent, "");
        assert_eq!(run(&some, args), (plain, stderr.to_owned()), "{args:?}");
    }
}

#[test]
fn malformed_truncated_and_error_answers_fail_like_docker() {
    let garbage = version_engine("1.47", || Answer::raw(b"garbage\r\n\r\n"));
    let out = client(&["-H", &garbage.host(), "version"], &[]);
    assert_exit(&out, 1);
    let url = format!("http://{}/v1.47/version", garbage.socket.display().to_string().replace('/', "%2F"));
    assert_eq!(text(&out.stderr), format!("Get \"{url}\": net/http: HTTP/1.x transport connection broken: malformed HTTP response \"garbage\".\n* Are you trying to connect to a TLS-enabled daemon without TLS?\n"));
    let truncated = version_engine("1.47", || Answer::raw(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"Version\":"));
    let out = client(&["-H", &truncated.host(), "version"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "unexpected EOF\n");
    let cut_events = version_engine("1.47", || Answer::raw(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"Type\":\"container\",\"Action\":\"create\"}\n{\"Type\":"));
    let out = client(&["-H", &cut_events.host(), "events"], &[]);
    assert_exit(&out, 1);
    assert_eq!((text(&out.stdout).as_str(), text(&out.stderr).as_str()), ("container create \n", "unexpected EOF\n"));
    let cut_pull = version_engine("1.47", || Answer::raw(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"status\":\"c6 transfer\"}\n{\"status\":"));
    let out = client(&["-H", &cut_pull.host(), "pull", "c6/app:1"], &[]);
    assert_exit(&out, 1);
    assert_eq!((text(&out.stdout).as_str(), text(&out.stderr).as_str()), ("c6 transfer\n", "unexpected EOF\n"), "a pull stream that breaks off");
    let bad_chunk = version_engine("1.47", || Answer::raw(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"));
    let out = client(&["-H", &bad_chunk.host(), "version"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "invalid byte in chunk length\n");
    let not_found = version_engine("1.47", || Answer::json("404 Not Found", r#"{"message":"page not found"}"#));
    let out = client(&["-H", &not_found.host(), "version"], &[]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "Error response from daemon: page not found\n");
    let text_error = version_engine("1.47", || Answer::raw(b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nboom\n"));
    let out = client(&["-H", &text_error.host(), "version"], &[]);
    assert_eq!(text(&out.stderr), "Error response from daemon: boom\n");
    let empty = version_engine("1.47", || Answer::raw(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n"));
    let out = client(&["-H", &empty.host(), "version"], &[]);
    let url = format!("http://{}/v1.47/version", empty.socket.display().to_string().replace('/', "%2F"));
    assert_eq!(text(&out.stderr), format!("request returned 500 Internal Server Error for API route and version {url}, check if the server supports the requested API version\n"));
}

#[test]
fn contexts_resolve_from_the_selected_config_directory() {
    let engine = version_engine("1.47", || Answer::json("200 OK", VERSION_BODY));
    let config = scratch("contexts");
    let id = "806fa28dc2ea0084c31fdd36efe5853804e8b573bae351792af8775cfd2af744";
    let meta = config.join("contexts/meta").join(id);
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::write(meta.join("meta.json"), format!(r#"{{"Name":"nonexist","Metadata":{{}},"Endpoints":{{"docker":{{"Host":"{}","SkipTLSVerify":false}}}}}}"#, engine.host())).unwrap();
    let config_arg = config.to_string_lossy().into_owned();
    let out = client(&["--config", &config_arg, "--context", "nonexist", "version"], &[]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).contains("\n Context:           nonexist\n"), "{}", text(&out.stdout));
    let out = client(&["version"], &[("DOCKER_CONFIG", &config_arg), ("DOCKER_CONTEXT", "nonexist")]);
    assert_exit(&out, 0);
    std::fs::write(config.join("config.json"), r#"{"currentContext":"nonexist"}"#).unwrap();
    let out = client(&["version"], &[("DOCKER_CONFIG", &config_arg)]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).contains("\n Context:           nonexist\n"), "currentContext selects the stored context, as in Docker: {}", text(&out.stdout));
    let out = client(&["version"], &[("DOCKER_CONFIG", &config_arg), ("DOCKER_CONTEXT", "default")]);
    assert_exit(&out, 1);
    assert!(text(&out.stderr).starts_with("failed to connect to the docker API at unix:///nonexistent/ctrs-default.sock;"), "DOCKER_CONTEXT comes before currentContext: {}", text(&out.stderr));
    std::fs::write(config.join("config.json"), r#"{"currentContext":"c10-nosuch"}"#).unwrap();
    let out = client(&["version"], &[("DOCKER_CONFIG", &config_arg)]);
    assert_exit(&out, 1);
    assert!(text(&out.stderr).starts_with("Failed to initialize: unable to resolve docker endpoint: context \"c10-nosuch\": context not found: open "), "a currentContext that names no context fails as in Docker: {}", text(&out.stderr));
    assert_eq!(engine.targets().len(), 6);
    let _ = std::fs::remove_dir_all(Path::new(&config));
}

#[test]
fn use_api_socket_is_refused_before_any_request() {
    let engine = version_engine("1.47", || Answer::json("200 OK", VERSION_BODY));
    for command in ["run", "create"] {
        let out = client(&["-H", &engine.host(), command, "--use-api-socket", "alpine:3.22", "true"], &[]);
        assert_exit(&out, 125);
        assert!(text(&out.stderr).starts_with(&format!("ctrs client: {command} --use-api-socket is refused: ")), "{}", text(&out.stderr));
    }
    assert!(engine.targets().iter().all(|t| !t.contains("/containers/create")), "nothing is created: {:?}", engine.targets());
}

/// `routes.txt`'s `200-cut`: half a body, then the connection closes.
const CUT: u16 = 0;

/// The fixture engine of `tests/client/`: answers from `routes` (in
/// `fixtures/`) as an engine of API `api`, as `fake_engine.py` does for the
/// oracle capture.
fn fixture_engine(routes: &str, api: &'static str) -> FakeEngine {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/client/fixtures");
    let routes: Vec<(String, String, u16, String)> = std::fs::read_to_string(dir.join(routes))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut parts = l.splitn(4, ' ');
            let (m, p, s, r) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
            (m.to_owned(), p.to_owned(), if s == "200-cut" { CUT } else { s.parse().unwrap() }, r.to_owned())
        })
        .collect();
    FakeEngine::start(move |seen| {
        let head = format!("Api-Version: {api}\r\nOstype: linux\r\nServer: Docker/29.5.2 (linux)\r\n");
        let path = seen.target.split('?').next().unwrap_or("");
        let path = path.strip_prefix(&format!("/v{api}")).unwrap_or(path);
        if path == "/_ping" {
            return Answer::raw(format!("HTTP/1.1 200 OK\r\n{head}Content-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\n\r\n").as_bytes());
        }
        let found = routes.iter().find(|(m, p, _, _)| *m == seen.method && p == path);
        if let Some((_, _, CUT, file)) = found {
            let body = std::fs::read_to_string(dir.join(file)).unwrap();
            return Answer::raw(format!("HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), &body[..body.len() / 2]).as_bytes());
        }
        let (status, body) = match found {
            Some((_, _, 200, file)) => (200, std::fs::read_to_string(dir.join(file)).unwrap()),
            Some((_, _, status, message)) => (*status, format!("{{\"message\":{message:?}}}\n")),
            None => (404, "{\"message\":\"page not found\"}\n".to_owned()),
        };
        let reason = if status == 200 { "OK" } else { "Not Found" };
        Answer::raw(format!("HTTP/1.1 {status} {reason}\r\n{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
    })
}

/// Shell words, for `cases.txt`: single and double quotes, no escapes
/// inside single quotes.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => word.extend(chars.next()),
                        q => word.push(q),
                    }
                }
            }
            ' ' | '\t' => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        out.push(word);
    }
    out
}

/// The normalization `tests/client/run.py` declares: relative times and
/// the padding their width changes; the client's name in messages; the
/// addresses Go's `fmt` prints for pointers, which differ from run to run;
/// the keys `info` prints for `Runtimes` in Go's map order, as a set.
fn normalized(text: &str) -> String {
    let text = &addresses(text);
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let sorted_keys;
        let line = match line.strip_prefix(" Runtimes: ") {
            Some(keys) => {
                let mut keys: Vec<&str> = keys.trim_end_matches('\n').split(' ').collect();
                keys.sort_unstable();
                sorted_keys = format!(" Runtimes: {}{}", keys.join(" "), if line.ends_with('\n') { "\n" } else { "" });
                sorted_keys.as_str()
            }
            None => line,
        };
        let mut words: Vec<String> = Vec::new();
        let tokens: Vec<&str> = line.split(' ').collect();
        let mut i = 0;
        while i < tokens.len() {
            let unit = tokens.get(i + 1).map(|u| u.trim_end_matches(['\n', ',', ')']));
            let is_unit = unit.is_some_and(|u| matches!(u, "second" | "seconds" | "minute" | "minutes" | "hour" | "hours" | "day" | "days" | "week" | "weeks" | "month" | "months" | "year" | "years"));
            let split = tokens[i].trim_end_matches(|c: char| c.is_ascii_digit()).len();
            let (prefix, number) = tokens[i].split_at(split);
            if is_unit && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
                && (prefix.is_empty() || prefix.ends_with("\":\"")) {
                let rest = &tokens[i + 1][unit.unwrap().len()..];
                words.push(format!("{prefix}<duration>{rest}"));
                i += 2;
                continue;
            }
            words.push(tokens[i].to_owned());
            i += 1;
        }
        let joined = words.join(" ");
        let mut collapsed = String::new();
        let mut spaces = 0;
        for c in joined.chars() {
            if c == ' ' {
                spaces += 1;
                continue;
            }
            if spaces > 0 {
                collapsed.push_str(if spaces > 1 { "  " } else { " " });
                spaces = 0;
            }
            collapsed.push(c);
        }
        if spaces > 0 {
            collapsed.push_str(if spaces > 1 { "  " } else { " " });
        }
        out.push_str(&collapsed);
    }
    out.replace("docker: ", "ctrs client: ").replace("'docker ", "'ctrs client ").replace("Usage:  docker ", "Usage:  ctrs client ")
}

#[test]
fn normalizes_relative_json_ages_without_changing_timestamps() {
    let earlier = "{\"CreatedAt\":\"2026-11-05T18:01:07Z\",\"CreatedSince\":\"3 weeks ago\"}\n";
    let later = "{\"CreatedAt\":\"2026-11-05T18:01:07Z\",\"CreatedSince\":\"4 weeks ago\"}\n";
    let changed_timestamp = "{\"CreatedAt\":\"2026-11-06T18:01:07Z\",\"CreatedSince\":\"4 weeks ago\"}\n";
    assert_eq!(normalized(earlier), normalized(later));
    assert_ne!(normalized(earlier), normalized(changed_timestamp));
}

/// `0x` and six or more hex digits, as `0xADDRESS`.
fn addresses(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("0x") {
        out.push_str(&rest[..at]);
        let digits = rest[at + 2..].bytes().take_while(u8::is_ascii_hexdigit).count();
        if digits >= 6 {
            out.push_str("0xADDRESS");
        } else {
            out.push_str(&rest[at..at + 2 + digits]);
        }
        rest = &rest[at + 2 + digits..];
    }
    out.push_str(rest);
    out
}

#[test]
fn fixture_cases_match_the_pinned_docker_cli() {
    let mut engines: Vec<((String, String), FakeEngine)> = Vec::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/client");
    let cases = std::fs::read_to_string(root.join("cases.txt")).unwrap();
    let mut failures = Vec::new();
    let mut count = 0;
    for line in cases.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')) {
        let mut columns = line.split('\t');
        let (name, args) = (columns.next().unwrap(), columns.next().unwrap());
        let options: Vec<&str> = columns.next().unwrap_or("").split(' ').collect();
        let server_only = options.contains(&"server");
        let option = |key: &str, default: &str| options.iter().find_map(|o| o.strip_prefix(key)).unwrap_or(default).to_owned();
        let key = (option("routes=", "routes.txt"), option("api=", "1.47"));
        if !engines.iter().any(|(k, _)| *k == key) {
            let api: &'static str = Box::leak(key.1.clone().into_boxed_str());
            engines.push((key.clone(), fixture_engine(&key.0, api)));
        }
        let engine = &engines.iter().find(|(k, _)| *k == key).expect("started above").1;
        let part = |s: String| if server_only { s.find("Server:").map_or(s.clone(), |at| s[at..].to_owned()) } else { s };
        let expected = |ext: &str| std::fs::read_to_string(root.join("expected").join(format!("{name}.{ext}"))).unwrap();
        let mut argv = vec!["-H".to_owned(), engine.host()];
        argv.extend(words(args));
        let before = engine.seen().len();
        let out = client(&argv.iter().map(String::as_str).collect::<Vec<_>>(), &[("TZ", "UTC")]);
        let requests: Vec<String> = engine.seen()[before..].iter().filter(|s| !s.target.ends_with("/_ping")).map(|s| format!("{} {}\n", s.method, s.target)).collect();
        let mut checks = vec![
            ("exit", expected("code").trim().to_owned(), out.status.code().unwrap_or(-1).to_string()),
            ("stdout", normalized(&part(expected("out"))), normalized(&part(text(&out.stdout)))),
            ("stderr", normalized(&expected("err")), normalized(&text(&out.stderr))),
            ("requests", expected("requests"), requests.concat()),
        ];
        // `docker info` lists the CLI plugins it finds, and the fixture was
        // recorded where there were none. A host with a system-wide plugin
        // directory (Alpine's /usr/libexec/docker/cli-plugins, or
        // /usr/local/lib/docker/cli-plugins) has plugins the client must
        // list, so the fixture's empty list is not the client's.
        if name == "c12-info-plugins-json" && checks[1].1.trim() == "[]|0" && checks[1].2.contains("\"Path\":\"/") {
            eprintln!("skipping {name}: this host has a system-wide CLI plugin directory");
            count += 1;
            continue;
        }
        for (what, want, got) in checks.drain(..) {
            if want != got {
                failures.push(format!("{name} {what}:\n--- docker 29.10.0\n{want}\n--- ctrs client\n{got}\n=== end {name}"));
            }
        }
        count += 1;
    }
    assert!(count >= 25, "cases.txt lists {count} cases");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn help_names_plugins_and_hides_hidden_commands() {
    use std::os::unix::fs::PermissionsExt;
    let config = scratch("help-plugins");
    let plugins = config.join("cli-plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let stub = plugins.join("docker-hello");
    std::fs::write(&stub, "#!/bin/sh\nif [ \"$1\" = docker-cli-plugin-metadata ]; then echo '{\"SchemaVersion\":\"0.1.0\",\"Vendor\":\"Test\",\"Version\":\"1\",\"ShortDescription\":\"Say hello\"}'; exit 0; fi\necho \"hello plugin: $*\"\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = config.to_string_lossy().into_owned();
    let bin = config.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // By a process of its own: a program that another test starts meanwhile
    // holds what this one has open for writing until it runs, and Linux runs
    // no file that is open for writing ("Text file busy").
    assert!(Command::new("cp").arg(env!("CARGO_BIN_EXE_ctrs")).arg(bin.join("ctrs")).status().unwrap().success());
    std::os::unix::fs::symlink("ctrs", bin.join("ctrs-client")).unwrap();
    for (args, want) in [(&["help", "hello"][..], "hello plugin: help hello\n"), (&["--help", "hello"][..], "hello plugin: --help hello\n")] {
        let out = client_from(&bin.join("ctrs"), args, &[("DOCKER_CONFIG", &dir)]);
        assert_exit(&out, 0);
        assert_eq!(text(&out.stdout), want, "{args:?} runs the plugin, as the Docker CLI does");
    }
    let out = client(&["--help", "c1-nosuch"], &[("DOCKER_CONFIG", &dir)]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).starts_with("Usage:  ctrs client [OPTIONS] COMMAND"), "--help with an unknown topic prints the top-level help");
    let out = client(&["system", "--help"], &[]);
    assert_exit(&out, 0);
    assert!(!text(&out.stdout).contains("dial-stdio"), "a hidden command stays out of group help: {}", text(&out.stdout));
    let _ = std::fs::remove_dir_all(&config);
}

#[test]
fn custom_headers_come_from_the_environment_or_config_json() {
    let engine = version_engine("1.47", || Answer::json("200 OK", VERSION_BODY));
    let config = scratch("headers");
    std::fs::write(config.join("config.json"), r#"{"HttpHeaders":{"x-from-config":"a"}}"#).unwrap();
    let dir = config.to_string_lossy().into_owned();
    let header_of = |seen: &Seen, name: &str| seen.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    assert_exit(&client(&["-H", &engine.host(), "version"], &[("DOCKER_CONFIG", &dir)]), 0);
    assert_exit(&client(&["-H", &engine.host(), "version"], &[("DOCKER_CONFIG", &dir), ("DOCKER_CUSTOM_HEADERS", "x-test=1,foo-bar=two")]), 0);
    let seen = engine.seen();
    assert!(seen[..2].iter().all(|s| header_of(s, "X-From-Config").as_deref() == Some("a")));
    assert!(seen[2..].iter().all(|s| header_of(s, "X-Test").as_deref() == Some("1") && header_of(s, "Foo-Bar").as_deref() == Some("two") && header_of(s, "X-From-Config").is_none()), "the variable replaces HttpHeaders, as in Docker");
    let out = client(&["-H", &engine.host(), "version"], &[("DOCKER_CUSTOM_HEADERS", "novalue")]);
    assert_exit(&out, 1);
    assert_eq!(text(&out.stderr), "Failed to initialize: failed to set custom headers from DOCKER_CUSTOM_HEADERS environment variable: missing \"=\" in key=value pair: 'novalue'\n");
    let _ = std::fs::remove_dir_all(&config);
}

#[test]
fn config_json_formats_apply_unless_overridden() {
    let engine = fixture_engine("routes.txt", "1.47");
    let config = scratch("formats");
    std::fs::write(config.join("config.json"), r#"{"psFormat":"{{.Names}}","imagesFormat":"{{.Repository}}:{{.Tag}}"}"#).unwrap();
    let dir = config.to_string_lossy().into_owned();
    let host = engine.host();
    let run = |args: &[&str]| {
        let mut argv = vec!["-H", host.as_str()];
        argv.extend_from_slice(args);
        let out = client(&argv, &[("DOCKER_CONFIG", &dir)]);
        assert_exit(&out, 0);
        text(&out.stdout)
    };
    assert_eq!(run(&["ps", "-a"]), "web\ndb\n");
    assert_eq!(run(&["ps", "-a", "-q"]), "8dfafdbc3a40\n2b1d6e09a7c4\n", "--quiet wins over psFormat");
    assert_eq!(run(&["ps", "-a", "--format", "{{.State}}"]), "running\nexited\n");
    assert_eq!(run(&["images"]), "nginx:1.27\nnginx:latest\nlocalhost:5000/pg:16\npostgres:<none>\n", "a repository with only a digest lists as <none>, as in images-fields");
    assert!(run(&["images", "--tree"]).starts_with("IMAGE "), "--tree wins over imagesFormat");
    let _ = std::fs::remove_dir_all(&config);
}

#[test]
fn a_signal_while_saving_to_a_file_leaves_no_file_and_ends_the_client() {
    use std::os::unix::process::ExitStatusExt;
    let (arrived, requests) = std::sync::mpsc::sync_channel::<()>(8);
    let arrived = Mutex::new(arrived);
    let engine = FakeEngine::start(move |seen| {
        if seen.target.ends_with("/_ping") {
            return ping("1.47");
        }
        let _ = arrived.lock().unwrap().send(());
        let head = b"HTTP/1.1 200 OK\r\nApi-Version: 1.47\r\nContent-Type: application/x-tar\r\nContent-Length: 1048576\r\n\r\n";
        if seen.target.contains("names=c6-before") { Answer::stalled(head) } else { Answer::stalled(&[&head[..], &[7u8; 70_000][..]].concat()) }
    });
    let dir = scratch("save-signal");
    let target = dir.join("out.tar");
    for (image, signal) in [("c6-before", libc::SIGINT), ("c6-during", libc::SIGINT), ("c6-during", libc::SIGTERM), ("c6-during", libc::SIGHUP), ("c6-during", libc::SIGQUIT)] {
        let home = scratch("home");
        let child = Command::new(env!("CARGO_BIN_EXE_ctrs"))
            .args(["client", "-H", &engine.host(), "save", "-o"])
            .arg(&target)
            .arg(image)
            .env_clear()
            .env("HOME", &home)
            .env("DOCKER_CONFIG", home.join("docker-config"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        requests.recv_timeout(Duration::from_secs(20)).expect("the client asks for the archive");
        if image == "c6-during" {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !std::fs::read_dir(&dir).unwrap().flatten().any(|e| e.metadata().is_ok_and(|m| m.len() > 0)) {
                assert!(std::time::Instant::now() < deadline, "the archive's first bytes never reached the temporary file");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // SAFETY: kill only sends a signal to the child this test started.
        assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.signal(), Some(signal), "{image}: ends by the signal; stderr: {}", text(&out.stderr));
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(left.is_empty(), "{image} {signal}: no file is left, found {left:?}");
        let _ = std::fs::remove_dir_all(&home);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn debug_mode_comes_from_the_flag_or_the_environment() {
    let engine = fixture_engine("routes.txt", "1.47");
    let host = engine.host();
    for (args, env, want) in [(&["info", "--format", "{{.ClientInfo.Debug}}"][..], &[][..], "false\n"), (&["-D", "info", "--format", "{{.ClientInfo.Debug}}"], &[], "true\n"), (&["info", "--format", "{{.ClientInfo.Debug}}"], &[("DEBUG", "1")], "true\n")] {
        let mut argv = vec!["-H", host.as_str()];
        argv.extend_from_slice(args);
        let out = client(&argv, env);
        assert_exit(&out, 0);
        assert_eq!(text(&out.stdout), want, "{args:?} {env:?}: Docker CLI 29.10.0's debug.IsEnabled reads -D or DEBUG");
    }
}
