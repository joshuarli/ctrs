//! `ctrs client` streams against a fake engine on a Unix socket: the
//! multiplexed framing split across reads, hijacked exec connections with
//! stdin's half-close, and failed upgrades and stream errors. The expected
//! bytes and messages are those Docker CLI 29.10.0 prints for the same
//! answers (checked with the pinned CLI against the same fake engine).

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
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn frame(stream: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![stream, 0, 0, 0];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// A request as the fake engine saw it, with what came on the connection
/// after the head (an upgraded stream's stdin, up to its half-close).
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

type Handler = dyn Fn(&Seen, &mut UnixStream, &mut BufReader<UnixStream>) + Send + Sync;

/// A fake engine whose accept loop stops, and whose socket goes, on drop.
struct Engine {
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Engine {
    fn start(handler: impl Fn(&Seen, &mut UnixStream, &mut BufReader<UnixStream>) + Send + Sync + 'static) -> Engine {
        let socket = PathBuf::from(format!("/tmp/ctrs-cs-{}-{}.sock", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Arc<Handler> = Arc::new(handler);
        let (log, flag) = (Arc::clone(&seen), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let (log, handler) = (Arc::clone(&log), Arc::clone(&handler));
                        workers.push(std::thread::spawn(move || serve(stream, &log, &*handler)));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Engine { socket, seen, stop, thread: Some(thread) }
    }

    fn host(&self) -> String {
        format!("unix://{}", self.socket.display())
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn serve(stream: UnixStream, log: &Mutex<Vec<Seen>>, handler: &Handler) {
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
        let mut chunked = false;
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
                if k.eq_ignore_ascii_case("transfer-encoding") && v.trim() == "chunked" {
                    chunked = true;
                }
                headers.push((k.to_owned(), v.trim().to_owned()));
            }
        }
        let mut body = vec![0; length];
        let _ = reader.read_exact(&mut body);
        if chunked {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size).unwrap();
                let n = usize::from_str_radix(size.trim(), 16).unwrap();
                let mut chunk = vec![0; n + 2];
                reader.read_exact(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
        }
        let seen = Seen { method, target, headers, body };
        log.lock().unwrap().push(seen.clone());
        if seen.target.ends_with("/_ping") {
            let _ = writer.write_all(b"HTTP/1.1 200 OK\r\nApi-Version: 1.47\r\nOstype: linux\r\nContent-Length: 0\r\n\r\n");
            continue;
        }
        handler(&seen, &mut writer, &mut reader);
        let _ = writer.shutdown(std::net::Shutdown::Both);
        return;
    }
}

fn path(seen: &Seen) -> String {
    let t = seen.target.split('?').next().unwrap_or("");
    t.split_once("/v1.47").map_or(t, |(_, rest)| rest).to_owned()
}

fn json(out: &mut UnixStream, status: &str, body: &str) {
    let _ = out.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
}

/// Writes `data` in pieces of `step` bytes, pausing between them.
fn trickle(out: &mut UnixStream, data: &[u8], step: usize) {
    for piece in data.chunks(step) {
        if out.write_all(piece).is_err() {
            return;
        }
        let _ = out.flush();
        std::thread::sleep(Duration::from_millis(1));
    }
}

const INSPECT: &str = r#"{"Id":"c0ffee","Name":"/web","State":{"Running":true,"Paused":false,"Restarting":false},"Config":{"Tty":false,"OpenStdin":true},"HostConfig":{"AutoRemove":false}}"#;

fn client(args: &[&str], stdin: &[u8]) -> Output {
    let home = std::env::temp_dir().join(format!("ctrs-cs-home-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&home).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ctrs"))
        .arg("client")
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("DOCKER_CONFIG", home.join("cfg"))
        .env("CTRS_SOCKET", "/nonexistent/ctrs-default.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let data = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let out = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn logs_demultiplex_frames_split_across_reads_and_chunks() {
    let mut wire = Vec::new();
    for i in 0..50 {
        wire.extend(frame(1, format!("out {i}\n").as_bytes()));
        wire.extend(frame(2, format!("err {i}\n").as_bytes()));
    }
    wire.extend(frame(1, &vec![b'z'; 100_000]));
    let body = wire.clone();
    let engine = Engine::start(move |seen, out, _| match path(seen).as_str() {
        "/containers/web/json" => json(out, "200 OK", INSPECT),
        "/containers/c0ffee/logs" => {
            let mut chunked = b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for part in body.chunks(997) {
                chunked.extend(format!("{:x}\r\n", part.len()).as_bytes());
                chunked.extend(part);
                chunked.extend(b"\r\n");
            }
            chunked.extend(b"0\r\n\r\n");
            trickle(out, &chunked, 333);
        }
        _ => json(out, "404 Not Found", r#"{"message":"page not found"}"#),
    });
    let out = client(&["-H", &engine.host(), "logs", "web"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let mut want_out = String::new();
    let mut want_err = String::new();
    for i in 0..50 {
        want_out.push_str(&format!("out {i}\n"));
        want_err.push_str(&format!("err {i}\n"));
    }
    want_out.push_str(&"z".repeat(100_000));
    assert_eq!(text(&out.stdout), want_out);
    assert_eq!(text(&out.stderr), want_err);
    let logs = engine.seen().into_iter().find(|s| s.target.contains("/logs")).unwrap();
    assert_eq!(logs.target, "/v1.47/containers/c0ffee/logs?stderr=1&stdout=1");
}

#[test]
fn a_system_error_frame_ends_the_stream_with_its_message() {
    let engine = Engine::start(|seen, out, _| match path(seen).as_str() {
        "/containers/web/json" => json(out, "200 OK", INSPECT),
        _ => {
            let mut body = frame(1, b"before\n");
            body.extend(frame(3, b"the log driver failed"));
            body.extend(frame(1, b"never\n"));
            let _ = out.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes());
            let _ = out.write_all(&body);
        }
    });
    let out = client(&["-H", &engine.host(), "logs", "web"], b"");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), "before\n");
    assert_eq!(text(&out.stderr), "error from daemon in stream: the log driver failed\n");
}

/// An exec whose process reads stdin to its end, then answers: the
/// engine sends its output only after the client half-closes.
fn exec_engine(exit: i32) -> Engine {
    Engine::start(move |seen, out, reader| match (seen.method.as_str(), path(seen).as_str()) {
        ("GET", "/containers/web/json") => json(out, "200 OK", INSPECT),
        ("POST", "/containers/web/exec") => json(out, "201 Created", r#"{"Id":"e1"}"#),
        ("POST", "/exec/e1/start") => {
            let _ = out.write_all(b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n");
            let mut stdin = Vec::new();
            let _ = reader.read_to_end(&mut stdin);
            let mut answer = frame(1, format!("got {} bytes\n", stdin.len()).as_bytes());
            answer.extend(frame(2, &stdin));
            trickle(out, &answer, 4093);
        }
        ("GET", "/exec/e1/json") => json(out, "200 OK", &format!(r#"{{"ID":"e1","Running":false,"ExitCode":{exit}}}"#)),
        _ => json(out, "404 Not Found", r#"{"message":"page not found"}"#),
    })
}

#[test]
fn exec_sends_stdin_half_closes_and_exits_with_the_process_status() {
    let engine = exec_engine(3);
    let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let out = client(&["-H", &engine.host(), "exec", "-i", "web", "cat", "-n"], &payload);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "got 200000 bytes\n");
    assert_eq!(out.stderr, payload);
    let seen = engine.seen();
    let create = seen.iter().find(|s| path(s) == "/containers/web/exec").unwrap();
    let body: serde_json::Value = serde_json::from_slice(&create.body).unwrap();
    assert_eq!(body["Cmd"], serde_json::json!(["cat", "-n"]));
    assert_eq!((body["AttachStdin"].as_bool(), body["AttachStdout"].as_bool(), body["Tty"].as_bool()), (Some(true), Some(true), Some(false)));
    let start = seen.iter().find(|s| path(s) == "/exec/e1/start").unwrap();
    let header = |k: &str| start.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
    assert_eq!((header("Connection").as_deref(), header("Upgrade").as_deref()), (Some("Upgrade"), Some("tcp")));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&start.body).unwrap(), serde_json::json!({"Detach": false, "Tty": false}));
}

#[test]
fn exec_without_stdin_half_closes_at_once() {
    let engine = exec_engine(0);
    let out = client(&["-H", &engine.host(), "exec", "web", "true"], b"ignored");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "got 0 bytes\n");
}

#[test]
fn an_upgrade_the_engine_refuses_fails_with_its_status() {
    let engine = Engine::start(|seen, out, _| match path(seen).as_str() {
        "/containers/web/json" => json(out, "200 OK", INSPECT),
        "/containers/web/exec" => json(out, "201 Created", r#"{"Id":"e1"}"#),
        _ => json(out, "500 Internal Server Error", r#"{"message":"exec failed"}"#),
    });
    let out = client(&["-H", &engine.host(), "exec", "web", "true"], b"");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr), "unable to upgrade to tcp, received 500\n");
}

#[test]
fn attach_streams_until_the_engine_closes_then_reports_the_exit() {
    let engine = Engine::start(|seen, out, _| match (seen.method.as_str(), path(seen).as_str()) {
        ("GET", "/containers/web/json") => json(out, "200 OK", INSPECT),
        ("POST", "/containers/web/wait") => {
            let _ = out.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
            std::thread::sleep(Duration::from_millis(300));
            let body = br#"{"Error":null,"StatusCode":42}"#;
            let _ = out.write_all(format!("{:x}\r\n", body.len()).as_bytes());
            let _ = out.write_all(body);
            let _ = out.write_all(b"\r\n0\r\n\r\n");
        }
        ("POST", "/containers/web/attach") => {
            let _ = out.write_all(b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n");
            let mut answer = frame(1, b"attached out\n");
            answer.extend(frame(2, b"attached err\n"));
            trickle(out, &answer, 3);
        }
        _ => json(out, "404 Not Found", r#"{"message":"page not found"}"#),
    });
    let out = client(&["-H", &engine.host(), "attach", "--no-stdin", "web"], b"");
    assert_eq!(out.status.code(), Some(42), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "attached out\n");
    assert_eq!(text(&out.stderr), "attached err\n");
    let attach = engine.seen().into_iter().find(|s| s.target.contains("/attach")).unwrap();
    assert_eq!(attach.target, "/v1.47/containers/web/attach?stderr=1&stdout=1&stream=1");
}

/// Ctrl+P, the last command in a shell, begins the detach keys. Typed on a
/// terminal it comes alone, which was taken for the end of the input: the
/// shell got nothing more.
#[test]
fn the_start_of_the_detach_keys_is_no_end_of_the_input() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let typed = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&typed);
    let engine = Engine::start(move |seen, out, input| match (seen.method.as_str(), path(seen).as_str()) {
        ("GET", "/containers/web/json") => json(out, "200 OK", &INSPECT.replace(r#""Tty":false"#, r#""Tty":true"#)),
        ("POST", "/containers/web/wait") => json(out, "200 OK", r#"{"Error":null,"StatusCode":7}"#),
        ("POST", "/containers/web/attach") => {
            let _ = out.write_all(b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n");
            let mut byte = [0];
            while !heard.lock().unwrap().ends_with(b"q") && input.read(&mut byte).is_ok_and(|n| n == 1) {
                heard.lock().unwrap().push(byte[0]);
            }
        }
        _ => json(out, "200 OK", ""),
    });
    let (mut ours, mut theirs) = (-1, -1);
    // SAFETY: openpty writes two descriptors, which nothing else owns.
    let (ours, theirs) = unsafe {
        assert_eq!(libc::openpty(&mut ours, &mut theirs, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
        (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
    };
    let home = std::env::temp_dir().join(format!("ctrs-cs-home-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&home).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ctrs"))
        .args(["client", "-H", &engine.host(), "attach", "web"])
        .env_clear()
        .env("HOME", &home)
        .env("DOCKER_CONFIG", home.join("cfg"))
        .stdin(theirs.try_clone().unwrap())
        .stdout(theirs.try_clone().unwrap())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let raw = || {
        // SAFETY: termios is a plain C struct that tcgetattr fills in.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: a terminal this test holds open.
        unsafe { libc::tcgetattr(theirs.as_raw_fd(), &mut t) == 0 && t.c_lflag & libc::ICANON == 0 }
    };
    while !raw() {
        assert!(std::time::Instant::now() < deadline, "the terminal was never put in raw mode");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut keyboard = std::fs::File::from(ours);
    for key in [b"\x10", b"q"] {
        keyboard.write_all(key).unwrap();
        std::thread::sleep(Duration::from_millis(200));
    }
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    let status = child.wait().unwrap();
    assert_eq!((typed.lock().unwrap().as_slice(), status.code()), (&b"\x10q"[..], Some(7)));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_truncated_frame_is_dropped_and_the_command_succeeds() {
    let engine = Engine::start(|seen, out, _| match path(seen).as_str() {
        "/containers/web/json" => json(out, "200 OK", INSPECT),
        _ => {
            let mut body = frame(1, b"whole\n");
            body.extend(&frame(1, b"cut short")[..11]);
            let _ = out.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            let _ = out.write_all(&body);
        }
    });
    let out = client(&["-H", &engine.host(), "logs", "web"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "whole\n");
}

/// Starts `ctrs client ARGS` with nothing on stdin, for a test that
/// signals it.
fn spawn_client(args: &[&str]) -> (std::process::Child, PathBuf) {
    let home = std::env::temp_dir().join(format!("ctrs-cs-home-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&home).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_ctrs"))
        .arg("client")
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("DOCKER_CONFIG", home.join("cfg"))
        .env("CTRS_SOCKET", "/nonexistent/ctrs-default.sock")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    (child, home)
}

fn interrupt(child: &std::process::Child) {
    // SAFETY: kill only sends a signal to the child this test started.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) }, 0);
}

#[test]
fn an_interrupt_ends_a_request_and_the_third_forces_an_attached_client_out() {
    let (began, requests) = std::sync::mpsc::sync_channel::<String>(16);
    let began = Mutex::new(began);
    let until_the_client_goes = |conn: &mut BufReader<UnixStream>| {
        let _ = conn.read(&mut [0u8; 1]);
    };
    let engine = Engine::start(move |seen, out, conn| match (seen.method.as_str(), path(seen).as_str()) {
        ("GET", "/containers/web/json") => json(out, "200 OK", INSPECT),
        ("POST", "/containers/web/kill") => {
            let _ = out.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
            let _ = began.lock().unwrap().send("kill".to_owned());
        }
        ("POST", "/containers/web/wait") => {
            let _ = out.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
            let _ = began.lock().unwrap().send("wait".to_owned());
            until_the_client_goes(conn);
        }
        ("POST", "/containers/web/attach") => {
            let _ = out.write_all(b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n");
            let _ = began.lock().unwrap().send("attach".to_owned());
            until_the_client_goes(conn);
        }
        _ => json(out, "404 Not Found", r#"{"message":"page not found"}"#),
    });
    let next = || requests.recv_timeout(Duration::from_secs(20)).expect("the engine hears from the client");

    let (child, home) = spawn_client(&["-H", &engine.host(), "wait", "web"]);
    assert_eq!(next(), "wait");
    interrupt(&child);
    let out = child.wait_with_output().unwrap();
    assert_eq!((out.status.code(), text(&out.stdout), text(&out.stderr)), (Some(130), String::new(), String::new()), "an interrupted request exits 128 plus the signal, silently");
    let _ = std::fs::remove_dir_all(&home);

    let (child, home) = spawn_client(&["-H", &engine.host(), "attach", "--no-stdin", "web"]);
    let mut started = vec![next(), next()];
    started.sort();
    assert_eq!(started, ["attach", "wait"]);
    for _ in 0..2 {
        interrupt(&child);
        assert_eq!(next(), "kill", "an interrupt goes to the container and the client streams on");
    }
    interrupt(&child);
    let out = child.wait_with_output().unwrap();
    assert_eq!((out.status.code(), text(&out.stderr)), (Some(1), "\ngot 3 SIGTERM/SIGINTs, forcefully exiting\n".to_owned()));
    let kills: Vec<String> = engine.seen().into_iter().filter(|s| s.target.contains("/kill")).map(|s| s.target).collect();
    assert!(kills.len() >= 2 && kills.iter().all(|k| k == "/v1.47/containers/web/kill?signal=INT"), "{kills:?}");
    let _ = std::fs::remove_dir_all(&home);
}

/// Path-stat headers and what Docker CLI 29.10.0 answered for each, from a
/// fake engine: a JSON decoder over a streaming base64 decoder, so the
/// value may be followed by anything, an unpadded end is `unexpected EOF`
/// only when the value needs it, and a bad byte's offset counts from the
/// chunk Go's decoder was reading.
#[test]
fn path_stat_headers_decode_as_docker_streams_them() {
    let cases: &[(&str, &str, Option<&str>)] = &[
        ("padded", "eyJuYW1lIjoieCIsInNpemUiOjUsIm1vZGUiOjQyMCwibXRpbWUiOiIyMDI2LTAxLTAxVDAwOjAwOjAwWiIsImxpbmtUYXJnZXQiOiIifQ==", None),
        ("unpadded", "eyJuYW1lIjoieCIsInNpemUiOjUsIm1vZGUiOjQyMCwibXRpbWUiOiIyMDI2LTAxLTAxVDAwOjAwOjAwWiIsImxpbmtUYXJnZXQiOiIifSAg", None),
        ("unpadded-cut", "eyJuYW1lIjoieCIsInNpemUiOjUsIm1vZGUiOjQyMCwibXRpbWUiOiIyMDI2LTAxLTAxVDAwOjAwOjAwWiIsImxpbmtUYXJnZXQiOiIifQ", Some("unexpected EOF")),
        ("after-padding", "eyJuYW1lIjoieCIsInNpemUiOjUsIm1vZGUiOjQyMCwibXRpbWUiOiIyMDI2LTAxLTAxVDAwOjAwOjAwWiIsImxpbmtUYXJnZXQiOiIifXg=abcd", None),
        ("second-value", "eyJuYW1lIjoieCIsInNpemUiOjUsIm1vZGUiOjQyMCwibXRpbWUiOiIyMDI2LTAxLTAxVDAwOjAwOjAwWiIsImxpbmtUYXJnZXQiOiIifSB7ImEiOjF9", None),
        ("bang", "!!!!", Some("illegal base64 data at input byte 0")),
        ("garbage", "eyJ=YQ==", Some("illegal base64 data at input byte 4")),
        ("empty", "", Some("EOF")),
        ("space", "ICAg", Some("EOF")),
        ("bad-json", "e2JhZH0=", Some("invalid character 'b' looking for beginning of object key string")),
        ("cut-json", "eyJuYW1lIjoieCI=", Some("unexpected EOF")),
        ("long-bad-early", "eyJuYW1lIjoibm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5u!m5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5uIiwic2l6ZSI6NSwibW9kZSI6NDIwLCJtdGltZSI6IjIwMjYtMDEtMDFUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6IiJ9", Some("illegal base64 data at input byte 132")),
        ("long-bad-late", "eyJuYW1lIjoibm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5u!m5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5uIiwic2l6ZSI6NSwibW9kZSI6NDIwLCJtdGltZSI6IjIwMjYtMDEtMDFUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6IiJ9", Some("illegal base64 data at input byte 20")),
        ("long-unpadded", "eyJuYW1lIjoibm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5ubm5uIiwic2l6ZSI6NSwibW9kZSI6NDIwLCJtdGltZSI6IjIwMjYtMDEtMDFUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6IiJ9", None),
        ("number", "MTIz", Some("json: cannot unmarshal number into Go value of type container.PathStat")),
    ];
    let headers: Vec<(String, String)> = cases.iter().map(|(name, header, _)| (format!("path=%2F{name}"), (*header).to_owned())).collect();
    let engine = Engine::start(move |seen, out, _| {
        let stat = headers.iter().find(|(key, _)| seen.target.split(['?', '&']).any(|part| part == key)).map_or("", |(_, header)| header.as_str());
        let _ = out.write_all(format!("HTTP/1.1 200 OK\r\nX-Docker-Container-Path-Stat: {stat}\r\nContent-Type: application/x-tar\r\nContent-Length: 0\r\n\r\n").as_bytes());
    });
    for (name, _, error) in cases {
        let out = client(&["-H", &engine.host(), "cp", &format!("web:/{name}"), "-"], b"");
        let want = error.map_or((Some(0), String::new()), |e| (Some(1), format!("unable to get resource stat from response: unable to decode container path stat header: {e}\n")));
        assert_eq!((out.status.code(), text(&out.stderr)), want, "{name}");
    }
}

#[test]
fn compressed_archives_from_the_engine_decompress_as_go_archive_does() {
    use std::os::unix::fs::PermissionsExt;
    let mut builder = tar::Builder::new(Vec::new());
    let mut dir = tar::Header::new_ustar();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_size(0);
    builder.append_data(&mut dir, "x", std::io::empty()).unwrap();
    let mut file = tar::Header::new_ustar();
    file.set_mode(0o640);
    file.set_size(9);
    builder.append_data(&mut file, "x/f", &b"hello c7\n"[..]).unwrap();
    let plain = builder.into_inner().unwrap();
    let gzip = |data: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    };
    let gz = gzip(&plain);
    let mut multi = gzip(&plain[..700]);
    multi.extend_from_slice(&gzip(&plain[700..]));
    let bodies: Vec<(&str, Vec<u8>)> = vec![
        ("plain", plain.clone()),
        ("gzip", gz.clone()),
        ("multi", multi),
        ("cut", gz[..gz.len() / 2].to_vec()),
        ("xz", include_bytes!("fixtures/archive-codecs/copy.tar.xz").to_vec()),
        ("bzip2", include_bytes!("fixtures/archive-codecs/copy.tar.bz2").to_vec()),
        ("zstd", include_bytes!("fixtures/archive-codecs/copy.tar.zst").to_vec()),
    ];
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/client/fixtures");
    let mut bodies = bodies;
    for name in ["cp-gzip-corrupt", "cp-gzip-block-type", "cp-gzip-reserved-flags"] {
        bodies.push((name, std::fs::read(fixtures.join(format!("{name}.gz"))).unwrap()));
    }
    let stat = "eyJuYW1lIjoieCIsInNpemUiOjY0LCJtb2RlIjoyMTQ3NDg0MTQxLCJtdGltZSI6IjIwMjYtMDEtMDFUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6IiJ9";
    let served = bodies.clone();
    let engine = Engine::start(move |seen, out, _| {
        let body = served.iter().find(|(name, _)| seen.target.split(['?', '&']).any(|part| part == format!("path=%2F{name}"))).map_or(&[][..], |(_, b)| b.as_slice());
        let body = if seen.method == "HEAD" { &[][..] } else { body };
        let _ = out.write_all(format!("HTTP/1.1 200 OK\r\nX-Docker-Container-Path-Stat: {stat}\r\nContent-Type: application/x-tar\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes());
        let _ = out.write_all(body);
    });
    let root = std::env::temp_dir().join(format!("ctrs-cs-cp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (tools, empty) = (root.join("tools"), root.join("empty"));
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::create_dir_all(&empty).unwrap();
    for tool in ["xz", "bzip2", "zstd"] {
        let path = tools.join(tool);
        std::fs::write(&path, format!("#!/bin/sh\necho invoked > {}\nexit 1\n", root.join(format!("{tool}-invoked")).display())).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let copy = |name: &str, path: &Path, into: &str| {
        let dest = root.join(format!("{name}-{}", path.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(&dest).unwrap();
        let target = if into == "existing" { dest.clone() } else { dest.join("renamed") };
        let out = Command::new(env!("CARGO_BIN_EXE_ctrs")).args(["client", "-H", &engine.host(), "cp", &format!("web:/{name}"), &target.to_string_lossy()]).env_clear().env("HOME", &root).env("DOCKER_CONFIG", root.join("cfg")).env("PATH", path).output().unwrap();
        let copied = std::fs::read(dest.join("x/f")).ok();
        (out.status.code(), text(&out.stderr), copied)
    };
    let hello = Some(b"hello c7\n".to_vec());
    for name in ["plain", "gzip", "multi"] {
        assert_eq!(copy(name, &empty, "existing"), (Some(0), String::new(), hello.clone()), "{name}");
    }
    assert_eq!(copy("plain", &empty, "new").0, Some(0));
    assert_eq!(copy("gzip", &empty, "new"), (Some(1), "unexpected EOF\n".to_owned(), None), "a renamed archive is read as tar before it is decompressed");
    assert_eq!(copy("cut", &empty, "existing").1, "unexpected EOF\n");
    let go = |name: &str| {
        let (code, stderr, copied) = copy(name, &empty, "existing");
        (code, stderr, copied.map(|c| c.len()))
    };
    assert_eq!(go("cp-gzip-corrupt"), (Some(1), "flate: corrupt input before offset 47\n".to_owned(), None), "Docker CLI 29.10.0's answer to this body");
    assert_eq!(go("cp-gzip-block-type"), (Some(1), "flate: corrupt input before offset 1\n".to_owned(), None), "Docker CLI 29.10.0's answer to this body");
    assert_eq!(go("cp-gzip-reserved-flags"), (Some(0), String::new(), Some(1800)), "Go's gzip reader ignores the reserved flag bits");
    for name in ["bzip2", "xz", "zstd"] {
        for path in [&empty, &tools] {
            assert_eq!(copy(name, path, "existing"), (Some(0), String::new(), hello.clone()), "{name}");
        }
        assert!(!root.join(format!("{name}-invoked")).exists(), "{name} executable ran");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn logs_since_and_until_fail_with_gos_time_errors() {
    let engine = Engine::start(|seen, out, _| match path(seen).as_str() {
        "/containers/web/json" => json(out, "200 OK", INSPECT),
        _ => {
            let _ = out.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    for (flag, value, error) in [
        ("--since", "c4-bogus", "parsing time \"c4-bogus\" as \"2006-01-02\": cannot parse \"c4-bogus\" as \"2006\""),
        ("--since", "2026-13-45", "parsing time \"2026-13-45\": month out of range"),
        ("--until", "2013-01-02T25:00", "parsing time \"2013-01-02T25:00\": hour out of range"),
        ("--since", "2013-01-02 13:00", "parsing time \"2013-01-02 13:00\": extra text: \" 13:00\""),
        ("--since", "1.5x", "failed to parse value as time or duration: \"1.5x\""),
    ] {
        let out = client(&["-H", &engine.host(), "logs", flag, value, "web"], b"");
        assert_eq!(out.status.code(), Some(1), "{value}");
        assert_eq!(text(&out.stderr), format!("invalid value for \"{}\": {error}\n", &flag[2..]));
    }
}
