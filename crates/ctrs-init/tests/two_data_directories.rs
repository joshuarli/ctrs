//! CTRS-265: an engine started with another data directory deletes nothing
//! of the one whose containers, layers and volumes are on the machine. Real
//! daemons and the real agent, in namespaces of their own with an empty
//! /var/lib/ctrs, so nothing of the machine's is touched. Needs root.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DATA: &str = "/var/lib/ctrs";
const OWNER: &str = "/var/lib/ctrs/owner";
const WAIT: Duration = Duration::from_secs(60);

/// Set in the copy of this test that runs in the namespaces: the daemon.
const DAEMON: &str = "CTRS_TEST_DAEMON";

#[test]
fn an_engine_deletes_nothing_of_another_data_directory() {
    if let Some(daemon) = std::env::var_os(DAEMON) {
        return in_namespaces(&PathBuf::from(daemon));
    }
    // SAFETY: a plain getter.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipped: needs root for namespaces");
        return;
    }
    // The daemon is another package's, which cargo builds for no test here.
    let built = Command::new(std::env::var_os("CARGO").expect("cargo runs the tests"))
        .args(["build", "--quiet", "-p", "ctrs", "--bin", "ctrs", "--message-format", "json-render-diagnostics"])
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(built.status.success(), "building the daemon: {}", built.status);
    let built = String::from_utf8(built.stdout).unwrap();
    let daemon = built.rsplit_once("\"executable\":\"").and_then(|(_, rest)| rest.split('"').next()).expect("cargo names the daemon it built");
    let status = Command::new("unshare")
        .args(["-m", "-n", "-p", "-f", "--mount-proc"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "an_engine_deletes_nothing_of_another_data_directory", "--nocapture"])
        .env(DAEMON, daemon)
        .status()
        .unwrap();
    assert!(status.success(), "in the namespaces: {status}");
}

fn in_namespaces(daemon: &Path) {
    let scratch = std::env::temp_dir().join("ctrs-two-data-directories");
    std::fs::create_dir_all(DATA).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    mount("none", "/", "", libc::MS_REC | libc::MS_PRIVATE);
    for dir in [DATA, "/run", scratch.to_str().unwrap()] {
        mount("tmpfs", dir, "tmpfs", 0);
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        // SAFETY: a valid NUL-terminated path.
        unsafe { libc::umount2(c"/sys/fs/cgroup".as_ptr(), libc::MNT_DETACH) };
        mount("cgroup2", "/sys/fs/cgroup", "cgroup2", 0);
    }
    let start = |name: &str| Engine::start(daemon, &scratch, name);

    // The first engine to start owns data that has no owner.
    let a = start("a");
    a.make_container();
    assert_eq!(a.runs(1), "runs 1 1");
    a.stop();
    let data = everything();
    assert!(data.keys().any(|p| p.ends_with("_data/db")) && data.keys().any(|p| p.ends_with("upper/data.txt")), "{data:?}");

    // One with other records can't use it, or a volume by its name.
    let b = start("b");
    b.is_refused(&scratch.join("a"));
    b.ok("POST", "/volumes/create", r#"{"Name":"v"}"#);
    b.ok("DELETE", "/volumes/v", "");
    b.stop();
    assert_eq!(everything(), data);

    // Its own engine goes on with it, also after a crash, and the other
    // stays out in the meantime.
    let a = start("a");
    assert_eq!(a.runs(2), "runs 2 2");
    a.ok("POST", "/containers/create?name=busy", &spec("read _", r#""OpenStdin":true,"#));
    a.ok("POST", "/containers/busy/start", "");
    // While it runs, too: said at once, before the wait for its agent, which
    // ends in another answer.
    let b = start("b");
    b.is_refused(&scratch.join("a"));
    b.stop();
    assert!(a.ok("GET", "/containers/busy/json", "").contains(r#""Running":true"#));
    a.crash();
    let b = start("b");
    b.is_refused(&scratch.join("a"));
    b.stop();
    let a = start("a");
    assert_eq!(a.runs(3), "runs 3 3");
    a.ok("DELETE", "/containers/busy", "");
    a.stop();

    // Moved, its records are still the same.
    std::fs::rename(scratch.join("a"), scratch.join("moved")).unwrap();
    let moved = start("moved");
    assert_eq!(moved.runs(4), "runs 4 4");
    moved.stop();

    // Restored without their id they are not known to be, until the data is
    // handed over as the refusal says; that deletes nothing, not even what
    // the records lack.
    std::fs::rename(scratch.join("moved"), scratch.join("restored")).unwrap();
    std::fs::remove_file(scratch.join("restored/engine.id")).unwrap();
    let unrecorded = ["containers", "layers"].map(|of| Path::new(DATA).join(of).join("c".repeat(64)));
    for dir in &unrecorded {
        std::fs::create_dir_all(dir.join("upper")).unwrap();
        std::fs::write(dir.join("upper/newer"), "than the backup").unwrap();
    }
    std::fs::write(unrecorded[1].with_extension("done"), "").unwrap();
    let restored = start("restored");
    let why = restored.is_refused(&scratch.join("moved"));
    let hand_over = why.split("hand them over with: ").nth(1).and_then(|rest| rest.split(". That").next()).unwrap();
    assert!(Command::new("sh").args(["-c", hand_over]).status().unwrap().success(), "{hand_over}");
    assert_eq!(restored.runs(5), "runs 5 5");
    restored.stop();
    let restored = start("restored");
    assert_eq!(restored.runs(6), "runs 6 6");
    restored.stop();
    assert!(unrecorded.iter().all(|dir| dir.join("upper/newer").exists()));

    // With no owner again, whoever starts first has it, and deletes what it
    // has no record of, as before.
    std::fs::remove_file(OWNER).unwrap();
    let b = start("b");
    b.make_container();
    assert!(!unrecorded.iter().any(|dir| dir.exists()));
    b.stop();
    let restored = start("restored");
    restored.is_refused(&scratch.join("b"));
    restored.stop();
}

/// Every file under the data root with its contents, by its path there.
fn everything() -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs: Vec<PathBuf> = ["containers", "layers", "volumes"].map(|d| Path::new(DATA).join(d)).into();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let (path, kind) = (entry.path(), entry.file_type().unwrap());
            let name = path.strip_prefix(DATA).unwrap().to_str().unwrap().to_owned();
            found.insert(name, if kind.is_file() { std::fs::read(&path).unwrap() } else { Vec::new() });
            if kind.is_dir() {
                dirs.push(path);
            }
        }
    }
    found
}

fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong) {
    let c = |s: &str| CString::new(s).unwrap();
    let (source, at, kind) = (c(source), c(target), c(kind));
    // SAFETY: valid NUL-terminated strings, and no data.
    let r = unsafe { libc::mount(source.as_ptr(), at.as_ptr(), kind.as_ptr(), flags, std::ptr::null()) };
    assert_eq!(r, 0, "mounting {target}: {}", std::io::Error::last_os_error());
}

/// A container of this machine's shell that runs `script`.
fn spec(script: &str, more: &str) -> String {
    let limits = r#""Ulimits":[{"Name":"nofile","Soft":1024,"Hard":1024}]"#;
    format!(r#"{{"Image":"shell","Cmd":["/bin/sh","-c","{script}"],{more}"HostConfig":{{"NetworkMode":"none","Binds":["v:/v"],{limits}}}}}"#)
}

/// This machine's shell and the libraries it loads, as a root filesystem.
fn shell() -> Vec<u8> {
    let libraries = Command::new("ldd").arg("/bin/sh").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let mut files: Vec<&str> = libraries.split_whitespace().filter(|w| w.starts_with('/')).map(|w| w.trim_end_matches(':')).collect();
    files.push("/bin/sh");
    files.sort_unstable();
    files.dedup();
    let mut tar = tar::Builder::new(Vec::new());
    for file in files {
        let bytes = std::fs::read(file).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        tar.append_data(&mut header, &file[1..], &bytes[..]).unwrap();
    }
    tar.into_inner().unwrap()
}

/// A daemon with the data directory `scratch/NAME`.
struct Engine {
    daemon: Child,
    socket: PathBuf,
    records: PathBuf,
    log: PathBuf,
}

impl Engine {
    fn start(daemon: &Path, scratch: &Path, name: &str) -> Engine {
        let (socket, records, log) = (PathBuf::from(format!("/run/{name}.sock")), scratch.join(name), scratch.join(format!("{name}.log")));
        let daemon = Command::new(daemon)
            .arg("daemon")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", scratch)
            .env("CTRS_STATE_DIR", scratch.join(format!("{name}-state")))
            .env("CTRS_DATA_DIR", &records)
            .env("CTRS_SOCKET", &socket)
            .env("CTRS_AGENT", env!("CARGO_BIN_EXE_ctrs-init"))
            .env("CTRS_IDLE_SECS", "0")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let engine = Engine { daemon, socket, records, log };
        let deadline = Instant::now() + WAIT;
        while engine.request("GET", "/_ping", b"").is_none() {
            assert!(Instant::now() < deadline, "no answer from {name}: {}", engine.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        engine
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The status and the rest of the answer.
    fn request(&self, method: &str, path: &str, body: &[u8]) -> Option<(u16, String)> {
        let mut conn = UnixStream::connect(&self.socket).ok()?;
        conn.set_read_timeout(Some(WAIT)).unwrap();
        write!(conn, "{method} {path} HTTP/1.1\r\nHost: ctrs\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()).ok()?;
        conn.write_all(body).ok()?;
        let mut answer = Vec::new();
        conn.read_to_end(&mut answer).ok()?;
        let answer = String::from_utf8_lossy(&answer).into_owned();
        Some((answer.split(' ').nth(1)?.parse().ok()?, answer))
    }

    fn ok(&self, method: &str, path: &str, body: &str) -> String {
        let (status, answer) = self.request(method, path, body.as_bytes()).unwrap();
        assert!((200..300).contains(&status) && !answer.contains("\"error\""), "{method} {path}: {answer}\n{}", self.log());
        answer
    }

    /// `keep` counts its runs in a file of its own and one in the volume `v`.
    fn make_container(&self) {
        let (status, answer) = self.request("POST", "/images/create?fromSrc=-&repo=shell", &shell()).unwrap();
        assert!(status == 200 && !answer.contains("\"error\""), "{answer}\n{}", self.log());
        let count = |file: &str| format!("echo x >> {file}; n=0; while read _; do n=$((n+1)); done < {file}; set -- $* $n; ");
        let script = format!("{}{}echo runs $*", count("/data.txt"), count("/v/db"));
        self.ok("POST", "/containers/create?name=keep", &spec(&script, ""));
    }

    /// What `keep` says of its `run`th run.
    fn runs(&self, run: usize) -> String {
        self.ok("POST", "/containers/keep/start", "");
        self.ok("POST", "/containers/keep/wait", "");
        let deadline = Instant::now() + WAIT;
        loop {
            let logs = self.ok("GET", "/containers/keep/logs?stdout=1&stderr=1", "");
            if let Some(at) = logs.match_indices("runs ").nth(run - 1).map(|(at, _)| at) {
                return logs[at..].lines().next().unwrap().trim().to_owned();
            }
            assert!(Instant::now() < deadline, "no run {run} in {logs}\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Its agent does not start, and says whose data it found; returns that.
    fn is_refused(&self, owner: &Path) -> String {
        let (status, why) = self.request("POST", "/ctrs/wake", b"").unwrap();
        assert!(status >= 400 && !why.contains("expected Hello"), "{why}");
        for dir in [owner, &self.records] {
            assert!(why.contains(dir.to_str().unwrap()), "{} is not in {why}", dir.display());
        }
        why
    }

    fn stop(mut self) {
        // SAFETY: signalling the daemon this test started and has not reaped.
        unsafe { libc::kill(self.daemon.id() as libc::pid_t, libc::SIGTERM) };
        self.daemon.wait().unwrap();
    }

    fn crash(mut self) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}: {}", self.records.display(), self.log());
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}
