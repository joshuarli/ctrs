//! CTRS-264: volume data that a removal leaves on the disk is logged and
//! reported by `ctrs engine status` and `system df`. The real daemon, driven
//! through its API, has a guest agent in this process: one that speaks the
//! wire protocol and keeps volume names for its disk. How the real agent
//! deletes a volume is tested in `ctrs-init` (`container::tests`).
//!
//! The daemon keeps its agent's sockets in /run, so this needs root.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ctrs_proto::{Hello, Msg};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
const LOGGED: &str = "a removed volume's data may be left behind";

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What the guest does with the next deletions.
#[derive(Clone, Copy, PartialEq)]
enum Deletes {
    All,
    /// Nothing, and says why. The data gets a name of its own.
    Fails(&'static str),
    /// Nothing: the agent dies on being asked.
    Dies,
    /// Nothing, and does not answer yet.
    Hangs,
}

/// The agent's half of the wire protocol over a set of volumes and the bytes
/// each takes, which outlives its restarts as the data disk does.
struct Guest {
    protocol: u16,
    volumes: Mutex<BTreeMap<String, u64>>,
    deletes: Mutex<Deletes>,
    asked: AtomicUsize,
    /// A measurement in progress: taken when asked for, sent once let go.
    measured: Mutex<Option<Vec<u8>>>,
    slow_to_measure: AtomicBool,
    control: Mutex<Option<UnixStream>>,
    boots: AtomicUsize,
    /// An agent that can't start.
    down: AtomicBool,
    stop: AtomicBool,
}

impl Guest {
    fn send(&self, msg: &[u8]) {
        if let Some(conn) = self.control.lock().unwrap().as_mut() {
            let _ = conn.write_all(msg);
        }
    }

    /// One life of the agent: from its dial to the daemon to the end of the
    /// connection.
    fn serve(&self, dir: &Path) {
        if self.down.load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut conn) = UnixStream::connect(dir.join(format!("h{}.sock", ctrs_proto::HOST_PORT))) else { return };
        *self.control.lock().unwrap() = Some(conn.try_clone().unwrap());
        self.boots.fetch_add(1, Ordering::SeqCst);
        self.send(&encoded(Msg::Hello(Hello { protocol: self.protocol, init_start_ns: 1, ready_ns: 2, mem_total_kib: 1 << 20, mem_available_kib: 1 << 20 })));
        while let Ok(frame) = read_frame(&mut conn) {
            match ctrs_proto::decode(&frame).unwrap() {
                Msg::Shutdown => break,
                Msg::RemoveVolume { name } => {
                    self.asked.fetch_add(1, Ordering::SeqCst);
                    let mut left = String::new();
                    let error = match *self.deletes.lock().unwrap() {
                        Deletes::All => {
                            self.volumes.lock().unwrap().remove(name);
                            None
                        }
                        Deletes::Fails(why) => {
                            if self.protocol == ctrs_proto::PROTOCOL {
                                left = format!("{name}.removed-1");
                                let mut volumes = self.volumes.lock().unwrap();
                                let data = volumes.remove(name).unwrap();
                                volumes.insert(left.clone(), data);
                            }
                            Some(why)
                        }
                        Deletes::Dies => break,
                        Deletes::Hangs => continue,
                    };
                    if self.protocol >= ctrs_proto::VOLUME_REMOVED_SINCE {
                        self.send(&encoded(Msg::VolumeRemoved { name, error, left: &left }));
                    }
                }
                Msg::UsageQuery => {
                    let lines: Vec<String> = self.volumes.lock().unwrap().iter().map(|(name, bytes)| format!("v {name} {bytes}")).collect();
                    let mut out = Vec::new();
                    ctrs_proto::encode_usage(&mut out, &lines);
                    if self.slow_to_measure.load(Ordering::SeqCst) {
                        *self.measured.lock().unwrap() = Some(out);
                    } else {
                        self.send(&out);
                    }
                }
                Msg::Ping(v) => self.send(&encoded(Msg::Pong(v))),
                Msg::StatsRequest => self.send(&encoded(Msg::Error("no stats here"))),
                Msg::SetTime(_) | Msg::Retain(_) | Msg::RetainLayers(_) | Msg::RemoveBridge { .. } => {}
                other => self.send(&encoded(Msg::Error(&format!("not in this guest: {other:?}")))),
            }
        }
        let _ = conn.shutdown(std::net::Shutdown::Both);
        self.control.lock().unwrap().take();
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

struct Engine {
    dir: PathBuf,
    daemon: Child,
    guest: Arc<Guest>,
}

impl Engine {
    /// None, after saying so, without root.
    fn start(name: &str, protocol: u16) -> Option<Engine> {
        if !ctrs_vmm::Vm::is_supported() {
            eprintln!("skipped: the daemon needs root to keep its agent's sockets");
            return None;
        }
        let dir = std::env::temp_dir().join(format!("ctrs-left-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The process the daemon starts as its agent only has to live, or to
        // fail while the guest here is down.
        let agent = dir.join("agent");
        let d = dir.display();
        std::fs::write(&agent, format!("#!/bin/sh\n[ ! -e {d}/down ] || exit 1\necho $$ > {d}/agent.pid\nexec sleep 300\n")).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = ctrs(&dir)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap())
            .spawn()
            .unwrap();
        let guest = Arc::new(Guest {
            protocol,
            volumes: Mutex::default(),
            deletes: Mutex::new(Deletes::All),
            asked: AtomicUsize::new(0),
            measured: Mutex::default(),
            slow_to_measure: AtomicBool::new(false),
            control: Mutex::default(),
            boots: AtomicUsize::new(0),
            down: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let (engine, pid, serving) = (daemon.id(), dir.join("agent.pid"), guest.clone());
        std::thread::spawn(move || {
            while !serving.stop.load(Ordering::SeqCst) {
                let lives = serving.boots.load(Ordering::SeqCst);
                if let Some(newest) = agent_dirs(engine).last() {
                    serving.serve(newest);
                }
                if serving.boots.load(Ordering::SeqCst) > lives {
                    kill(&pid);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let engine = Engine { dir, daemon, guest };
        wait_until("the daemon answers", || engine.try_request("GET", "/_ping", "").is_ok());
        Some(engine)
    }

    fn try_request(&self, method: &str, path: &str, body: &str) -> io::Result<(u16, String)> {
        let mut conn = UnixStream::connect(self.dir.join("docker.sock"))?;
        conn.set_read_timeout(Some(WAIT))?;
        write!(conn, "{method} {path} HTTP/1.1\r\nHost: ctrs\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())?;
        let mut answer = String::new();
        conn.read_to_string(&mut answer)?;
        let status = answer.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((status, answer.split_once("\r\n\r\n").map(|(_, body)| body.to_owned()).unwrap_or_default()))
    }

    fn ok(&self, method: &str, path: &str, body: &str) -> String {
        let (status, answer) = self.try_request(method, path, body).unwrap_or_else(|e| panic!("{method} {path}: {e}\n{}", self.log()));
        assert!((200..300).contains(&status), "{method} {path}: {status} {answer}\n{}", self.log());
        answer
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    /// The log's lines on data left behind.
    fn logged(&self) -> Vec<String> {
        self.log().lines().filter(|l| l.contains(LOGGED)).map(str::to_owned).collect()
    }

    /// A volume, with `bytes` of data as if a container had written them.
    fn volume(&self, name: &str, bytes: u64) {
        self.ok("POST", "/volumes/create", &json!({"Name": name}).to_string());
        self.guest.volumes.lock().unwrap().insert(name.to_owned(), bytes);
    }

    fn remove(&self, name: &str) {
        self.ok("DELETE", &format!("/volumes/{name}"), "");
    }

    fn deletes(&self, how: Deletes) {
        *self.guest.deletes.lock().unwrap() = how;
    }

    /// `system df` in full.
    fn df(&self) -> Value {
        serde_json::from_str(&self.ok("GET", "/system/df", "")).unwrap()
    }

    /// The left-behind volumes `system df` shows, with their sizes.
    fn df_shows(&self) -> Vec<(String, i64)> {
        self.df()["LeftBehindVolumes"].as_array().into_iter().flatten().map(|v| (v["Name"].as_str().unwrap().to_owned(), v["Size"].as_i64().unwrap())).collect()
    }

    /// `ctrs engine status`, as text.
    fn status(&self) -> String {
        let out = ctrs(&self.dir).args(["engine", "status"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// Once `name` is the one volume reported: with its log line, which
    /// gives `reason`, and the size only a measurement tells.
    fn leaves(&self, name: &str, reason: &str, bytes: i64) {
        wait_until("the log says so", || !self.logged().is_empty());
        let logged = self.logged();
        assert!(logged.len() == 1 && logged[0].contains(name) && logged[0].contains(reason), "{logged:?}");
        let status = self.status();
        assert!(status.contains(&format!("warning: volume data may be left behind: {name} (unknown until `docker system df` measures it)")), "{status}");
        *self.guest.deletes.lock().unwrap() = Deletes::All;
        assert_eq!(self.df_shows(), [(name.to_owned(), bytes)]);
        let status = self.status();
        assert!(status.contains(&format!("warning: volume data left behind: {name} ({bytes}B)")), "{status}");
        assert!(!self.ok("GET", "/volumes", "").contains(name), "it is no volume");
        assert!(self.guest.volumes.lock().unwrap().contains_key(name), "and nothing deletes it");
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
        kill(&self.dir.join("agent.pid"));
        for dir in agent_dirs(self.daemon.id()) {
            let _ = std::fs::remove_dir_all(dir);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn ctrs(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ctrs"));
    c.env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", dir)
        .env("CTRS_STATE_DIR", dir.join("state"))
        .env("CTRS_DATA_DIR", dir.join("data"))
        .env("CTRS_SOCKET", dir.join("docker.sock"))
        .env("CTRS_AGENT", dir.join("agent"))
        .env("CTRS_IDLE_SECS", "0");
    c
}

/// Ends the placeholder this test's daemon started as its agent.
fn kill(pidfile: &Path) {
    if let Some(pid) = std::fs::read_to_string(pidfile).ok().and_then(|p| p.trim().parse::<libc::pid_t>().ok()) {
        let _ = std::fs::remove_file(pidfile);
        // SAFETY: signalling the placeholder agent, a child of this test's daemon.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

#[test]
fn a_removed_volume_with_no_data_left_is_reported_nowhere() {
    let Some(engine) = Engine::start("clean", ctrs_proto::PROTOCOL) else { return };
    engine.volume("gone", 4096);
    engine.volume("kept", 8192);
    let before = engine.df();
    engine.remove("gone");
    wait_until("its data is deleted", || !engine.guest.volumes.lock().unwrap().contains_key("gone"));
    let after = engine.df();
    assert!(after.get("LeftBehindVolumes").is_none(), "{after}");
    assert_eq!(after.as_object().unwrap().keys().collect::<Vec<_>>(), before.as_object().unwrap().keys().collect::<Vec<_>>());
    assert_eq!(after["Volumes"].as_array().unwrap().len(), 1);
    assert!(!engine.status().contains("left behind"), "{}", engine.status());
    assert!(engine.logged().is_empty());
}

/// The first hole: no agent to delete it, because none starts.
#[test]
fn a_deletion_skipped_without_an_agent_is_reported() {
    let Some(engine) = Engine::start("skipped", ctrs_proto::PROTOCOL) else { return };
    engine.volume("orphan", 512);
    std::fs::write(engine.dir.join("down"), "").unwrap();
    engine.guest.down.store(true, Ordering::SeqCst);
    engine.remove("orphan");
    assert_eq!(engine.guest.asked.load(Ordering::SeqCst), 0);
    assert_eq!(engine.df_shows(), [("orphan".to_owned(), -1)], "with no agent to measure it");
    std::fs::remove_file(engine.dir.join("down")).unwrap();
    engine.guest.down.store(false, Ordering::SeqCst);
    engine.leaves("orphan", "the agent exited", 512);
}

/// The second: the agent dies with the deletion unanswered.
#[test]
fn a_deletion_the_agent_dies_in_is_reported() {
    let Some(engine) = Engine::start("dies", ctrs_proto::PROTOCOL) else { return };
    engine.volume("orphan", 512);
    engine.deletes(Deletes::Dies);
    engine.remove("orphan");
    engine.leaves("orphan", "the guest agent stopped before it answered", 512);
}

/// The third: the agent could not delete it, or not all of it.
#[test]
fn a_deletion_that_fails_is_reported() {
    let Some(engine) = Engine::start("fails", ctrs_proto::PROTOCOL) else { return };
    engine.volume("orphan", 512);
    engine.volume("other", 100);
    engine.deletes(Deletes::Fails("it is still mounted"));
    engine.remove("orphan");
    engine.leaves("orphan.removed-1", "it is still mounted", 512);

    // Docker's own figures stay those of the volumes there are.
    let df: Value = serde_json::from_str(&engine.ok("GET", "/v1.52/system/df", "")).unwrap();
    assert_eq!((&df["VolumeUsage"]["TotalCount"], &df["VolumeUsage"]["TotalSize"]), (&json!(1), &json!(100)));
    assert_eq!(df["Volumes"].as_array().unwrap().len(), 1);
    let images = engine.ok("GET", "/v1.52/system/df?type=image", "");
    assert!(!images.contains("LeftBehindVolumes"), "{images}");

    // A new one by the old name is another.
    engine.ok("POST", "/volumes/create", &json!({"Name": "orphan"}).to_string());
    assert_eq!(engine.df_shows(), [("orphan.removed-1".to_owned(), 512)]);
    engine.remove("orphan");
    // A volume of the name it has now has the data back, and takes it along.
    engine.ok("POST", "/volumes/create", &json!({"Name": "orphan.removed-1"}).to_string());
    assert!(engine.df_shows().is_empty());
    engine.remove("orphan.removed-1");
    wait_until("its data is deleted", || !engine.guest.volumes.lock().unwrap().contains_key("orphan.removed-1"));
    assert!(engine.df_shows().is_empty() && !engine.status().contains("left behind"));
}

/// An engine that stops gives its agent 10 s, less than a large volume takes.
#[test]
fn a_deletion_the_engines_stop_cuts_short_is_logged() {
    let Some(mut engine) = Engine::start("stop", ctrs_proto::PROTOCOL) else { return };
    engine.volume("orphan", 512);
    engine.deletes(Deletes::Hangs);
    engine.remove("orphan");
    wait_until("the agent is asked", || engine.guest.asked.load(Ordering::SeqCst) == 1);
    engine.ok("POST", "/ctrs/shutdown", "");
    wait_until("the daemon exits", || engine.daemon.try_wait().unwrap().is_some());
    let logged = engine.logged();
    assert!(logged.len() == 1 && logged[0].contains("orphan"), "{logged:?}\n{}", engine.log());
}

/// Volumes on their way out, and one deleted under a measurement that still
/// names it, are not left behind.
#[test]
fn a_volume_being_removed_is_not_reported() {
    let Some(engine) = Engine::start("moment", ctrs_proto::PROTOCOL) else { return };
    engine.volume("leaving", 512);
    engine.deletes(Deletes::Hangs);
    engine.remove("leaving");
    assert!(engine.df_shows().is_empty(), "its deletion is under way");
    assert!(!engine.status().contains("leaving"));
    engine.guest.volumes.lock().unwrap().remove("leaving");
    engine.guest.send(&encoded(Msg::VolumeRemoved { name: "leaving", error: None, left: "" }));

    engine.deletes(Deletes::All);
    engine.volume("quick", 512);
    engine.guest.slow_to_measure.store(true, Ordering::SeqCst);
    std::thread::scope(|s| {
        let df = s.spawn(|| engine.df_shows());
        wait_until("the guest measures", || engine.guest.measured.lock().unwrap().is_some());
        engine.remove("quick");
        wait_until("its data is deleted", || !engine.guest.volumes.lock().unwrap().contains_key("quick"));
        let measured = engine.guest.measured.lock().unwrap().take().unwrap();
        engine.guest.send(&measured);
        assert!(df.join().unwrap().is_empty(), "it was deleted while the guest measured");
    });
    engine.guest.slow_to_measure.store(false, Ordering::SeqCst);
    assert!(!engine.status().contains("quick"));
    assert!(engine.logged().is_empty());
}

/// A volume can be made again before the guest has answered for the one
/// removed: a failure it tells of then is that one's.
#[test]
fn a_late_failure_is_not_taken_for_the_new_volume() {
    let Some(engine) = Engine::start("late", ctrs_proto::PROTOCOL) else { return };
    engine.volume("again", 512);
    engine.deletes(Deletes::Hangs);
    engine.remove("again");
    engine.volume("again", 1024);
    engine.guest.send(&encoded(Msg::VolumeRemoved { name: "again", error: Some("too late"), left: "again.removed-1" }));
    wait_until("the log says so", || !engine.logged().is_empty());
    assert!(engine.ok("GET", "/volumes", "").contains("again"));
    assert!(engine.status().contains("warning: volume data may be left behind: again.removed-1 (unknown"), "{}", engine.status());

    // Nor is the old one's success taken for the new one's, which fails.
    engine.remove("again");
    engine.volume("again", 2048);
    engine.remove("again");
    engine.guest.send(&encoded(Msg::VolumeRemoved { name: "again", error: None, left: "" }));
    engine.guest.send(&encoded(Msg::VolumeRemoved { name: "again", error: Some("too late"), left: "again.removed-1" }));
    wait_until("the log says so", || engine.logged().len() == 2);
    let status = engine.status();
    assert!(status.contains("may be left behind: again.removed-1 (unknown") && !status.contains("behind: again ("), "{status}");
}

/// `engine status` neither starts the agent nor waits for a measurement, and
/// says that it can't know yet.
#[test]
fn status_asks_the_guest_nothing() {
    let Some(engine) = Engine::start("asleep", ctrs_proto::PROTOCOL) else { return };
    engine.guest.volumes.lock().unwrap().insert("before".into(), 2048);
    assert!(engine.status().contains("volume data left behind by earlier runs: unknown until `docker system df` measures it"), "{}", engine.status());
    assert_eq!(engine.guest.boots.load(Ordering::SeqCst), 0);
    assert_eq!(engine.df_shows(), [("before".to_owned(), 2048)], "whoever left it");
    let status = engine.status();
    assert!(status.contains("volume data left behind: before (2.05kB)") && !status.contains("earlier runs"), "{status}");
}

/// Agents from before protocol 16 answer nothing, and are waited for in
/// nothing: what they leave shows once they measure it.
#[test]
fn an_older_agent_deletes_volumes_as_it_did() {
    for protocol in ctrs_proto::MIN_AGENT_PROTOCOL..ctrs_proto::VOLUME_REMOVED_SINCE {
        let Some(engine) = Engine::start(&format!("older-{protocol}"), protocol) else { return };
        engine.volume("gone", 512);
        engine.volume("orphan", 512);
        engine.remove("gone");
        wait_until("its data is deleted", || !engine.guest.volumes.lock().unwrap().contains_key("gone"));
        assert!(engine.df_shows().is_empty(), "protocol {protocol}");
        engine.deletes(Deletes::Fails("not said"));
        engine.remove("orphan");
        wait_until("the agent is asked", || engine.guest.asked.load(Ordering::SeqCst) == 2);
        assert_eq!(engine.df_shows(), [("orphan".to_owned(), 512)], "protocol {protocol}");
        assert!(engine.logged().is_empty());
    }
}
