use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// An engine that outlives its socket: `/version` names `process` as the
/// engine, and `/ctrs/shutdown` removes the socket while `process` keeps
/// running, as the daemon does while it stops containers and the VM. The
/// first request gets no answer when it is `deaf`, and the socket then stays
/// for ten more after the shutdown's.
struct FakeEngine {
    dir: PathBuf,
    socket: PathBuf,
    process: Child,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl FakeEngine {
    fn start(dir: &Path, deaf: bool, shut: mpsc::Sender<()>) -> FakeEngine {
        std::fs::create_dir_all(dir).unwrap();
        let socket = dir.join("docker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let process = Command::new("sleep").arg("60").spawn().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (served, pid, stopping) = (socket.clone(), process.id(), stop.clone());
        let server = std::thread::spawn(move || serve(&listener, &served, pid, deaf, &stopping, &shut));
        FakeEngine { dir: dir.to_owned(), socket, process, stop, server: Some(server) }
    }
}

impl Drop for FakeEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn serve(listener: &UnixListener, socket: &Path, engine_pid: u32, deaf: bool, stop: &AtomicBool, shut: &mpsc::Sender<()>) {
    let mut left = None;
    for (n, conn) in listener.incoming().enumerate() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(conn) = conn else { return };
        if deaf && n == 0 {
            continue;
        }
        if answer(conn, engine_pid).unwrap_or(false) {
            left = Some(if deaf { 10 } else { 0 });
        } else if let Some(more) = &mut left {
            *more -= 1;
        }
        if left == Some(0) {
            let _ = std::fs::remove_file(socket);
            let _ = shut.send(());
            return;
        }
    }
}

/// One request; true when it asked the engine to shut down.
fn answer(mut conn: UnixStream, engine_pid: u32) -> io::Result<bool> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 0 && header != "\r\n" {
        header.clear();
    }
    if request.starts_with("POST /ctrs/shutdown ") {
        conn.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")?;
        return Ok(true);
    }
    let body = format!("{{\"EnginePid\":{engine_pid}}}");
    write!(conn, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())?;
    Ok(false)
}

#[test]
fn engine_stop_returns_only_after_the_engine_process_has_exited() {
    let dir = std::env::temp_dir().join(format!("ctrs-engine-stop-{}", std::process::id()));
    let (shut, shut_seen) = mpsc::channel();
    let mut engine = FakeEngine::start(&dir, false, shut);

    let mut stop = Command::new(env!("CARGO_BIN_EXE_ctrs"))
        .args(["engine", "stop"])
        .env_clear()
        .env("HOME", &dir)
        .env("CTRS_STATE_DIR", &dir)
        .env("CTRS_SOCKET", &engine.socket)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    shut_seen.recv_timeout(Duration::from_secs(10)).expect("ctrs engine stop never asked the engine to shut down");
    std::thread::sleep(Duration::from_secs(1));
    let early = stop.try_wait().unwrap();
    if early.is_some() {
        let output = stop.wait_with_output().unwrap();
        panic!("ctrs engine stop returned while the engine process still held its data root: {output:?}");
    }

    engine.process.kill().unwrap();
    engine.process.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while stop.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = stop.kill();
            panic!("ctrs engine stop did not return after the engine exited");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = stop.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ctrs: stopped\n");
}

/// An engine whose pid no answer has told yet was taken for the next one, and
/// the stop said "stopped" at once.
#[test]
fn engine_stop_waits_for_an_engine_that_was_slow_to_answer() {
    let dir = std::env::temp_dir().join(format!("ctrs-engine-slow-{}", std::process::id()));
    let (shut, shut_seen) = mpsc::channel();
    let engine = FakeEngine::start(&dir, true, shut);
    let output = Command::new(env!("CARGO_BIN_EXE_ctrs"))
        .args(["engine", "stop"])
        .env_clear()
        .env("HOME", &dir)
        .env("CTRS_STATE_DIR", &dir)
        .env("CTRS_SOCKET", &engine.socket)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(shut_seen.try_recv().is_ok(), "the engine still answers: {output:?}");
}

/// With no engine there: where to go on, in words that work.
#[test]
fn a_stopped_engine_is_told_of_with_the_command_that_starts_it() {
    let dir = std::env::temp_dir().join(format!("ctrs-engine-hint-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("state/logs")).unwrap();
    std::fs::write(dir.join("docker"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(dir.join("docker"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("state/logs/daemon.log"), "{\"ts\":\"2026-12-27T12:00:00.000Z\",\"level\":\"info\",\"part\":\"daemon\",\"msg\":\"a line of the engine\"}\n").unwrap();
    let ctrs = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_ctrs"))
            .args(args)
            .env_clear()
            .env("PATH", &dir)
            .env("HOME", &dir)
            .env("CTRS_STATE_DIR", dir.join("state"))
            .env("CTRS_SOCKET", dir.join("docker.sock"))
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap())
    };
    let (ok, said) = ctrs(&["ps"]);
    assert!(!ok && said.contains("start it with `ctrs engine start`"), "{said}");
    // The report has the logs from where this engine keeps them.
    let report = dir.join("report");
    let (ok, said) = ctrs(&["diag", "report", "--out", report.to_str().unwrap()]);
    let text = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ok && text.contains("a line of the engine"), "{said}\n{text}");
}
