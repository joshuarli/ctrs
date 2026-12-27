//! Real daemons and the real agent, in namespaces of their own with an empty
//! /var/lib/ctrs, so nothing of the machine's is touched. Needs root.
//!
//! CTRS-265: an engine started with another data directory deletes nothing
//! of the one whose containers, layers and volumes are on the machine.
//! The others test what Compose, health checks and servers rely on.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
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
    in_namespaces("an_engine_deletes_nothing_of_another_data_directory", owned_data);
}

/// Data from a release that kept no owner, on the first start after it.
#[test]
fn data_without_an_owner_is_refused_when_it_looks_like_anothers() {
    in_namespaces("data_without_an_owner_is_refused_when_it_looks_like_anothers", unowned_data);
}

/// Runs `case` of the test `name` in namespaces of its own, with the daemon
/// and a directory for the engines' data directories. One at a time: the
/// cgroups are the machine's.
fn in_namespaces(name: &str, case: fn(&Path, &Path)) {
    if let Some(daemon) = std::env::var_os(DAEMON) {
        return case(&PathBuf::from(daemon), &private_dirs());
    }
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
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
        .args(["--exact", name, "--nocapture"])
        .env(DAEMON, daemon)
        .status()
        .unwrap();
    assert!(status.success(), "in the namespaces: {status}");
}

fn private_dirs() -> PathBuf {
    let scratch = std::env::temp_dir().join("ctrs-two-data-directories");
    std::fs::create_dir_all(DATA).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    mount("none", "/", "", libc::MS_REC | libc::MS_PRIVATE, "");
    for dir in [DATA, "/run", scratch.to_str().unwrap()] {
        mount("tmpfs", dir, "tmpfs", 0, "");
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        // SAFETY: a valid NUL-terminated path.
        unsafe { libc::umount2(c"/sys/fs/cgroup".as_ptr(), libc::MNT_DETACH) };
        mount("cgroup2", "/sys/fs/cgroup", "cgroup2", 0, "");
    }
    scratch
}

/// Compose reads the engine's time and asks for the events since then.
/// Without it a `compose up` that stays attached fails.
#[test]
fn info_has_the_engines_time() {
    in_namespaces("info_has_the_engines_time", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        let said = |v: &str, key: &str| v.split(&format!("\"{key}\":\"")).nth(1).and_then(|rest| rest.split('"').next()).map(str::to_owned);
        let of_event = || {
            a.ok("POST", "/volumes/create", r#"{"Name":"v"}"#);
            let made = said(&a.ok("GET", "/volumes/v", ""), "CreatedAt").unwrap();
            a.ok("DELETE", "/volumes/v", "");
            made[..19].to_owned()
        };
        let before = of_event();
        let time = said(&a.ok("GET", "/info", ""), "SystemTime").expect("the engine reports its time");
        let after = of_event();
        assert!(time.ends_with('Z') && *before <= time[..19] && time[..19] <= *after, "{before} {time} {after}");
        a.stop();
    });
}

/// A start by hand is a new beginning for a container that kept crashing.
#[test]
fn a_crash_after_a_start_by_hand_is_the_first_of_a_row() {
    in_namespaces("a_crash_after_a_start_by_hand_is_the_first_of_a_row", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=crash", &spec("exit 3", "").replace(r#""HostConfig":{"#, r#""HostConfig":{"RestartPolicy":{"Name":"always"},"#));
        let crashes = |times: usize| {
            let count = format!(r#""RestartCount":{times},"#);
            let started = Instant::now();
            while !a.ok("GET", "/containers/crash/json", "").contains(&count) {
                assert!(started.elapsed() < WAIT, "it never crashed {times} times");
                std::thread::sleep(Duration::from_millis(5));
            }
            started.elapsed()
        };
        a.ok("POST", "/containers/crash/start", "");
        // Waits of 0.1, 0.2, 0.4 and 0.8 seconds, and the next one is 1.6.
        assert!(crashes(5) > Duration::from_millis(1500));
        a.ok("POST", "/containers/crash/stop", "");
        a.ok("POST", "/containers/crash/start", "");
        let took = crashes(3);
        assert!(took < Duration::from_millis(1500), "two restarts took {took:?}");
        a.ok("DELETE", "/containers/crash?force=1", "");
        a.stop();
    });
}

/// What a container said last before it went quiet was in the engine's memory
/// alone until its next line, and gone with an engine that was killed.
#[test]
fn a_killed_engine_has_what_a_container_said() {
    in_namespaces("a_killed_engine_has_what_a_container_said", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=quiet", &spec("echo ready; exec sleep 60", ""));
        a.ok("POST", "/containers/quiet/start", "");
        std::thread::sleep(Duration::from_secs(3));
        a.crash();
        let a = Engine::start(daemon, scratch, "a");
        let said = a.ok("GET", "/containers/quiet/logs?stdout=1", "");
        assert!(said.contains("ready"), "{said}");
        a.ok("DELETE", "/containers/quiet?force=1", "");
        a.stop();
    });
}

/// A folder given with `-v` and deleted since is made again at each start,
/// whoever starts the container; the start was refused.
#[test]
fn a_folder_that_has_gone_is_made_again() {
    in_namespaces("a_folder_that_has_gone_is_made_again", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let folder = |name: &str| scratch.join(name).join("deep");
        let binds = format!(r#""Binds":["{}:/s"]"#, folder("binds").display());
        let mounts = format!(r#""Mounts":[{{"Type":"bind","Source":"{}","Target":"/s","BindOptions":{{"CreateMountpoint":true}}}}]"#, folder("mounts").display());
        for (name, mounted) in [("binds", binds), ("mounts", mounts)] {
            let always = format!(r#""RestartPolicy":{{"Name":"always"}},{mounted}"#);
            a.ok("POST", &format!("/containers/create?name={name}"), &spec("trap exit TERM; echo > /s/ran; while :; do sleep 0.1; done", "").replace(r#""Binds":["v:/v"]"#, &always));
            a.ok("POST", &format!("/containers/{name}/start"), "");
        }
        let ran = |name: &str| {
            let started = Instant::now();
            while !folder(name).join("ran").exists() {
                assert!(started.elapsed() < WAIT, "{name} did not run");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        for name in ["binds", "mounts"] {
            ran(name);
            a.ok("POST", &format!("/containers/{name}/stop?t=0"), "");
            std::fs::remove_dir_all(scratch.join(name)).unwrap();
            a.ok("POST", &format!("/containers/{name}/start"), "");
            ran(name);
        }
        a.stop();
        for name in ["binds", "mounts"] {
            std::fs::remove_dir_all(scratch.join(name)).unwrap();
        }
        let a = Engine::start(daemon, scratch, "a");
        for name in ["binds", "mounts"] {
            ran(name);
            // It can be the place of a drive that is not mounted yet.
            assert!(a.log().lines().any(|l| l.contains("missing folder") && l.contains(folder(name).to_str().unwrap())), "{}", a.log());
            a.ok("POST", &format!("/containers/{name}/stop?t=0"), "");
            // Something else on the way there: the start says so.
            std::fs::remove_dir_all(scratch.join(name)).unwrap();
            std::fs::write(scratch.join(name), "").unwrap();
            let (status, said) = a.request("POST", &format!("/containers/{name}/start"), b"").unwrap();
            assert!(status == 500 && said.contains("error while creating mount source path"), "{status} {said}");
            a.ok("DELETE", &format!("/containers/{name}"), "");
        }
        a.stop();
    });
}

/// `--restart always` starts a container with the engine after a
/// `docker stop` too, and from then on after each exit; it did not come back
/// from its first exit.
#[test]
fn a_stop_is_forgotten_once_the_engine_starts_the_container() {
    in_namespaces("a_stop_is_forgotten_once_the_engine_starts_the_container", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let always = r#""HostConfig":{"RestartPolicy":{"Name":"always"},"#;
        a.ok("POST", "/containers/create?name=web", &spec("echo >> /v/runs; sleep 0.3", "").replace(r#""HostConfig":{"#, always));
        let runs = || std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/runs")).unwrap_or_default().lines().count();
        a.ok("POST", "/containers/web/start", "");
        a.ok("POST", "/containers/web/stop?t=0", "");
        let before = runs();
        a.stop();
        let a = Engine::start(daemon, scratch, "a");
        let started = Instant::now();
        while runs() < before + 3 {
            assert!(started.elapsed() < WAIT, "it ran {} times: {}", runs() - before, a.ok("GET", "/containers/web/json", ""));
            std::thread::sleep(Duration::from_millis(5));
        }
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// What was mounted with `--mount`, and annotations, were missing in what
/// inspect says of the request: a program that makes the container again from
/// it, as Watchtower does, left them out, volumes with their data included.
#[test]
fn inspect_shows_the_mounts_a_container_was_made_with() {
    in_namespaces("inspect_shows_the_mounts_a_container_was_made_with", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let folder = scratch.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let folder = folder.display();
        let bind = format!(r#"{{"Type":"bind","Source":"{folder}","Target":"/bind","ReadOnly":true,"BindOptions":{{"Propagation":"rslave"}}}}"#);
        let volume = r#"{"Type":"volume","Source":"data","Target":"/data","VolumeOptions":{"NoCopy":true,"Labels":{"a":"b"},"DriverConfig":{}}}"#;
        let tmpfs = r#"{"Type":"tmpfs","Target":"/t","TmpfsOptions":{"SizeBytes":1048576,"Mode":448}}"#;
        // What says nothing is not shown, as with Docker.
        let given = format!(r#""Annotations":{{"a":"b"}},"ContainerIDFile":"/tmp/cid","Mounts":[{bind},{volume},{},{{"Type":"volume","Source":"","Target":"/anonymous","ReadOnly":false,"BindOptions":null}}]"#, tmpfs.replace("448", r#"448,"Options":[]"#));
        let binds = format!(r#""Binds":["v:/v","r:/r:ro","{folder}:/b:ro,rshared","{folder}:/c"],{given}"#);
        a.ok("POST", "/containers/create?name=web", &spec("exit", r#""Volumes":{"/image":{}},"#).replace(r#""Binds":["v:/v"]"#, &binds));
        let mounts = format!(r#""Mounts":[{bind},{volume},{tmpfs},{{"Type":"volume","Target":"/anonymous"}}]"#);
        let modes = |text: &str| {
            let part = |s: &str| (s.split('"').next().unwrap().to_owned(), s.split_once(r#""Mode":""#).unwrap().1.split('"').next().unwrap().to_owned());
            text.split(r#""Destination":""#).skip(1).map(part).collect::<Vec<_>>()
        };
        // From the engine that made it, then from its record.
        let mut a = a;
        for last in [false, true] {
            let said = a.ok("GET", "/containers/web/json", "");
            assert!(said.contains(&mounts), "{said}");
            assert!(said.contains(r#""Annotations":{"a":"b"}"#) && said.contains(r#""ContainerIDFile":"/tmp/cid""#), "{said}");
            let modes = modes(&said);
            for (at, mode) in [("/v", "z"), ("/r", "ro"), ("/b", "ro,rshared"), ("/c", ""), ("/bind", ""), ("/data", "z"), ("/t", ""), ("/image", "")] {
                assert!(modes.contains(&(at.to_owned(), mode.to_owned())), "{at} {modes:?}");
            }
            a.stop();
            if last {
                return;
            }
            a = Engine::start(daemon, scratch, "a");
        }
    });
}

/// `ctrs engine start` while the engine still gave its containers their stop
/// timeouts failed, and `ctrs engine stop` said that nothing ran.
#[test]
fn an_engine_that_is_stopping_is_waited_for() {
    in_namespaces("an_engine_that_is_stopping_is_waited_for", |daemon, scratch| {
        let ctrs = |args: &[&str]| {
            let mut c = Command::new(daemon);
            c.args(args).env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").env("HOME", scratch).env("CTRS_IDLE_SECS", "0").env("CTRS_AGENT", env!("CARGO_BIN_EXE_ctrs-init"));
            c.env("CTRS_STATE_DIR", scratch.join("a-state")).env("CTRS_DATA_DIR", scratch.join("a")).env("CTRS_SOCKET", "/run/a.sock");
            c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
        };
        let said = |c: Child| {
            let out = c.wait_with_output().unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
        };
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("trap '' TERM; while :; do sleep 0.1; done", r#""StopTimeout":3,"#));
        a.ok("POST", "/containers/web/start", "");
        let (socket, pid) = (a.socket.clone(), a.daemon.id());
        // The first is interrupted, and the second too must find the engine.
        let mut first = ctrs(&["engine", "stop"]);
        let asked = Instant::now();
        while socket.exists() {
            assert!(asked.elapsed() < WAIT, "it was not told to stop");
            std::thread::sleep(Duration::from_millis(5));
        }
        first.kill().unwrap();
        first.wait().unwrap();
        assert_eq!(said(ctrs(&["engine", "status"])), (Some(1), format!("ctrs: stopping (pid {pid})\n")));
        assert_eq!(said(ctrs(&["engine", "status", "--json"])), (Some(1), format!("{{\"pid\":{pid},\"running\":false,\"stopping\":true}}\n")));
        let (stops, starts) = ([ctrs(&["engine", "stop"]), ctrs(&["engine", "stop"])], [ctrs(&["engine", "start"]), ctrs(&["engine", "start"])]);
        std::thread::sleep(Duration::from_millis(500));
        let mut old = a;
        assert!(old.daemon.try_wait().unwrap().is_none(), "it ended before its container's stop timeout");
        old.daemon.wait().unwrap();
        for stop in stops {
            assert_eq!(said(stop), (Some(0), "ctrs: stopped\n".into()));
        }
        for start in starts {
            let (code, text) = said(start);
            assert!(code == Some(0) && text.contains("ctrs: running (pid "), "{code:?} {text}");
        }
        assert!(old.ok("GET", "/containers/web/json", "").contains(r#""ExitCode":137"#));
        assert_eq!(said(ctrs(&["engine", "stop"])).0, Some(0));
        assert_eq!(said(ctrs(&["engine", "stop"])), (Some(0), "ctrs: not running\n".into()));
    });
}

/// `docker pause web web` sends both at once, and both were told that they
/// had paused it.
#[test]
fn a_container_is_paused_once() {
    in_namespaces("a_container_is_paused_once", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("exec sleep 60", ""));
        a.ok("POST", "/containers/web/start", "");
        for _ in 0..20 {
            for (action, refused) in [("pause", 409), ("unpause", 500)] {
                let mut told = std::thread::scope(|s| {
                    let asked: Vec<_> = (0..4).map(|_| s.spawn(|| a.request("POST", &format!("/containers/web/{action}"), b"").unwrap().0)).collect();
                    asked.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
                });
                told.sort_unstable();
                assert_eq!(told, [204, refused, refused, refused], "{action}");
            }
        }
        let events = a.ok("GET", &format!("/events?since=0&until={}&filters=%7B%22event%22%3A%5B%22pause%22%2C%22unpause%22%5D%7D", now_secs() + 1), "");
        assert_eq!(events.matches(r#""Action":"pause""#).count(), 20);
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// An exec that came to a container just as it was paused was started frozen,
/// and for ten seconds the engine did nothing for any container.
#[test]
fn an_exec_beside_a_pause_holds_nobody_up() {
    in_namespaces("an_exec_beside_a_pause_holds_nobody_up", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let healthy = r#""Healthcheck":{"Test":["CMD","/bin/sh","-c",":"],"Interval":1000000,"Retries":1},"#;
        a.ok("POST", "/containers/create?name=web", &spec("while :; do sleep 0.1; done", healthy));
        a.ok("POST", "/containers/web/start", "");
        // Frozen as a pause does it, before the engine knows: refused once,
        // the exec runs like any other after it.
        let web = a.ok("GET", "/containers/web/json", "");
        let pid = web.split_once("\"Pid\":").unwrap().1.split(',').next().unwrap().trim();
        let group = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let freeze = Path::new("/sys/fs/cgroup").join(group.trim().rsplit_once(":/").unwrap().1).join("cgroup.freeze");
        let exec = a.ok("POST", "/containers/web/exec", r#"{"AttachStdout":true,"Cmd":["/bin/sh","-c","echo first; echo last; exit 3"]}"#);
        let id = exec.split('"').nth(3).unwrap();
        let start = || a.request("POST", &format!("/exec/{id}/start"), br#"{"Detach":false}"#).unwrap();
        std::fs::write(&freeze, "1").unwrap();
        let refused = start();
        std::fs::write(&freeze, "0").unwrap();
        assert!(refused.0 == 409 && refused.1.contains("is paused, unpause the container before exec"), "{refused:?}");
        let (_, said) = start();
        assert!(said.contains("first\n") && said.contains("last\n"), "{said:?}");
        let exec = a.ok("GET", &format!("/exec/{id}/json"), "");
        assert!(exec.contains(r#""ExitCode":3"#), "{exec}");
        // As they happen: the engine keeps few of its past events.
        let mut events = UnixStream::connect(&a.socket).unwrap();
        write!(events, "GET /events?filters=%7B%22event%22%3A%5B%22health_status%22%5D%7D HTTP/1.1\r\nHost: ctrs\r\n\r\n").unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::SeqCst) {
                        let (made, said) = a.request("POST", "/containers/web/exec", br#"{"Cmd":["/bin/sh","-c",":"]}"#).unwrap();
                        assert!(matches!(made, 201 | 409), "{made} {said}");
                        let Some(id) = said.split('"').nth(3).filter(|_| made == 201) else { continue };
                        let (ran, said) = a.request("POST", &format!("/exec/{id}/start"), br#"{"Detach":true}"#).unwrap();
                        assert!(ran == 200 || ran == 409 && said.contains("is paused, unpause the container before exec"), "{ran} {said}");
                    }
                });
            }
            let mut longest = Duration::ZERO;
            for _ in 0..200 {
                for action in ["pause", "unpause"] {
                    let started = Instant::now();
                    a.ok("POST", &format!("/containers/web/{action}"), "");
                    longest = longest.max(started.elapsed());
                }
                if longest > Duration::from_secs(5) {
                    break;
                }
            }
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(longest < Duration::from_secs(5), "{longest:?}");
        });
        events.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut health = Vec::new();
        let _ = events.read_to_end(&mut health);
        let health = String::from_utf8_lossy(&health);
        assert!(health.contains("health_status: healthy") && !health.contains("unhealthy"), "{health}");
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// A message to the guest agent, or from it, that was longer than 1 MiB ended
/// the connection, and with it every container: a start or an exec with a
/// large environment, or `docker top` where programs have long arguments.
#[test]
fn a_long_message_ends_no_container() {
    in_namespaces("a_long_message_ends_no_container", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=other", &spec("exec sleep 100", ""));
        a.ok("POST", "/containers/other/start", "");
        // As much as Linux gives a program with a stack of 8 MiB, and more.
        let env = |kib: usize| (0..kib / 100).map(|i| format!(r#""A{i}={}""#, "a".repeat(100 << 10))).collect::<Vec<_>>().join(",");
        for (name, kib, code) in [("large", 1800, 0), ("larger", 6000, 255)] {
            a.ok("POST", &format!("/containers/create?name={name}"), &spec("echo ${#A17}", &format!(r#""Env":[{}],"#, env(kib))));
            a.ok("POST", &format!("/containers/{name}/start"), "");
            assert!(a.ok("POST", &format!("/containers/{name}/wait"), "").contains(&format!(r#""StatusCode":{code}"#)), "{name}");
            let said = a.ok("GET", &format!("/containers/{name}/logs?stdout=1&stderr=1"), "");
            assert!(said.contains(if code == 0 { "102400\n" } else { "argument list too long" }), "{said:?}");
        }
        let made = a.ok("POST", "/containers/other/exec", &format!(r#"{{"AttachStdout":true,"Cmd":["/bin/sh","-c","echo ${{#A17}}"],"Env":[{}]}}"#, env(1800)));
        let (status, said) = a.request("POST", &format!("/exec/{}/start", made.split('"').nth(3).unwrap()), b"{}").unwrap();
        assert!(status == 200 && said.contains("102400\n"), "{status} {said:?}");

        // Each of its shells has the arguments of the first.
        let long = "x".repeat(120_000);
        let shells = "for i in 1 2 3 4 5 6 7 8 9 10 11 12; do (while :; do sleep 1; done) & done; wait";
        let many = spec("", "").replace(r#"["/bin/sh","-c",""]"#, &format!(r#"["/bin/sh","-c","{shells}","{long}"]"#));
        a.ok("POST", "/containers/create?name=many", &many);
        a.ok("POST", "/containers/many/start", "");
        let started = Instant::now();
        while a.ok("GET", "/containers/many/top", "").matches(&long).count() < 13 {
            assert!(started.elapsed() < WAIT, "not all shells run");
            std::thread::sleep(Duration::from_millis(20));
        }
        for name in ["other", "many"] {
            assert!(a.ok("GET", &format!("/containers/{name}/json"), "").contains(r#""Running":true"#), "{name} was ended");
        }
        for name in ["other", "many", "large", "larger"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        a.stop();
    });
}

/// `docker compose up` and `logs -f` ask about a container when they hear that
/// it has exited, and leave one that does not run. In a `docker restart` it
/// was between two runs then, and they stopped following it.
#[test]
fn a_container_in_a_restart_runs_to_whoever_asks() {
    in_namespaces("a_container_in_a_restart_runs_to_whoever_asks", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("trap 'exit 0' TERM; while :; do sleep 0.02; done", ""));
        a.ok("POST", "/containers/web/start", "");
        let mut events = UnixStream::connect(&a.socket).unwrap();
        events.set_read_timeout(Some(WAIT)).unwrap();
        write!(events, "GET /events?filters=%7B%22event%22%3A%5B%22die%22%5D%7D HTTP/1.1\r\nHost: ctrs\r\n\r\n").unwrap();
        let mut events = BufReader::new(events).lines().map(Result::unwrap);
        events.find(|line| line.is_empty());
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..12 {
                    a.ok("POST", "/containers/web/restart?t=9", "");
                }
            });
            for _ in 0..12 {
                events.find(|line| line.contains(r#""Action":"die""#)).unwrap();
                let web = a.ok("GET", "/containers/web/json", "");
                assert!(web.contains(r#""Running":true"#), "{web}");
            }
        });
        // One that is stopped does not.
        a.ok("POST", "/containers/web/stop?t=9", "");
        assert!(a.ok("GET", "/containers/web/json", "").contains(r#""Running":false"#));
        a.ok("DELETE", "/containers/web", "");
        a.stop();
    });
}

/// The size of a terminal that changed while its program was being started
/// was lost: the guest had no terminal yet.
#[test]
fn a_size_given_during_a_start_counts() {
    in_namespaces("a_size_given_during_a_start_counts", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let held = spec("exec sleep 100", r#""Tty":true,"StopSignal":"KILL","#).replace(r#""HostConfig":{"#, r#""HostConfig":{"CgroupParent":"/ctrs-held","#);
        a.ok("POST", "/containers/create?name=web", &held);
        a.ok("POST", "/containers/web/start", "");
        // What is cloned into it stands still before its first step. It
        // outlives this test: thawed however the test ends.
        struct Held(PathBuf);
        impl Drop for Held {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "0");
            }
        }
        let parent = Held(PathBuf::from("/sys/fs/cgroup/ctrs-held/cgroup.freeze"));
        let size = |what: &str| {
            let said = a.ok("GET", what, "");
            let pid = said.split_once("\"Pid\":").unwrap().1.split([',', '}']).next().unwrap().trim();
            let terminal = std::fs::File::open(format!("/proc/{pid}/fd/0")).unwrap();
            // SAFETY: a zeroed winsize is valid, and the call writes one.
            unsafe {
                let mut size: libc::winsize = std::mem::zeroed();
                assert_eq!(libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&terminal), libc::TIOCGWINSZ, &mut size), 0);
                (size.ws_row, size.ws_col)
            }
        };
        let started = |path: &str, body: &str, resize: &str| {
            std::fs::write(&parent.0, "1").unwrap();
            std::thread::scope(|s| {
                let start = s.spawn(|| a.request("POST", path, body.as_bytes()).unwrap());
                std::thread::sleep(Duration::from_millis(300));
                for size in ["h=30&w=90", "h=40&w=120"] {
                    a.ok("POST", &format!("{resize}/resize?{size}"), "");
                }
                assert!(!start.is_finished());
                std::fs::write(&parent.0, "0").unwrap();
                let (status, said) = start.join().unwrap();
                assert!(matches!(status, 200 | 204), "{status} {said}");
            });
        };
        let made = a.ok("POST", "/containers/web/exec", r#"{"Tty":true,"ConsoleSize":[20,60],"Cmd":["/bin/sleep","100"]}"#);
        let exec = format!("/exec/{}", made.split('"').nth(3).unwrap());
        started(&format!("{exec}/start"), r#"{"Detach":true,"Tty":true}"#, &exec);
        assert_eq!(size(&format!("{exec}/json")), (40, 120));
        a.ok("POST", "/containers/web/stop?t=0", "");
        started("/containers/web/start", "", "/containers/web");
        assert_eq!(size("/containers/web/json"), (40, 120));
        a.ok("POST", "/containers/web/resize?h=50&w=150", "");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(size("/containers/web/json"), (50, 150));
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// The end of a program with a terminal was told a tenth of a second late: the
/// terminal, hung up by then, was left alone for that long.
#[test]
fn a_terminal_ends_with_its_program() {
    in_namespaces("a_terminal_ends_with_its_program", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("exec sleep 100", ""));
        a.ok("POST", "/containers/web/start", "");
        let took = |_| {
            let made = a.ok("POST", "/containers/web/exec", r#"{"AttachStdout":true,"Tty":true,"Cmd":["/bin/sh","-c","echo hello"]}"#);
            let asked = Instant::now();
            let (status, said) = a.request("POST", &format!("/exec/{}/start", made.split('"').nth(3).unwrap()), br#"{"Tty":true}"#).unwrap();
            assert!(status == 200 && said.contains("hello\r\n"), "{status} {said:?}");
            asked.elapsed()
        };
        // The best of ten, whatever else this machine does.
        let best = (0..10).map(took).min().unwrap();
        assert!(best < Duration::from_millis(80), "{best:?}");
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// The guest agent waited up to ten seconds for a program to begin, and did
/// nothing for any other container meanwhile. A program can be held up by a
/// network folder that does not answer; here its /etc/passwd has no writer.
#[test]
fn a_program_that_is_slow_to_begin_holds_up_no_other() {
    in_namespaces("a_program_that_is_slow_to_begin_holds_up_no_other", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let ends = r#""StopSignal":"KILL","#;
        for name in ["slow", "other"] {
            a.ok("POST", &format!("/containers/create?name={name}"), &spec("exec sleep 100", ends));
            a.ok("POST", &format!("/containers/{name}/start"), "");
        }
        let exec = |container: &str, more: &str, script: &str| {
            let made = a.ok("POST", &format!("/containers/{container}/exec"), &format!(r#"{{"AttachStdout":true,{more}"Cmd":["/bin/sh","-c","{script}"]}}"#));
            made.split('"').nth(3).unwrap().to_owned()
        };
        let open = |id: &str| {
            let mut c = UnixStream::connect(&a.socket).unwrap();
            c.set_read_timeout(Some(WAIT)).unwrap();
            write!(c, "POST /exec/{id}/start HTTP/1.1\r\nHost: ctrs\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 16\r\n\r\n{{\"Detach\":false}}").unwrap();
            c
        };
        let pid = |container: &str| {
            let said = a.ok("GET", &format!("/containers/{container}/json"), "");
            said.split_once("\"Pid\":").unwrap().1.split(',').next().unwrap().trim().parse::<u32>().unwrap()
        };
        let etc = PathBuf::from(format!("/proc/{}/root/etc", pid("slow")));
        let _ = std::fs::remove_file(etc.join("passwd"));
        let fifo = std::ffi::CString::new(etc.join("passwd").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0, "{}", std::io::Error::last_os_error());
        // Whoever waits for a writer goes on, with an empty file.
        let let_go = || {
            use std::os::unix::fs::OpenOptionsExt;
            for process in std::fs::read_dir("/proc").unwrap().flatten() {
                let passwd = process.path().join("root/etc/passwd");
                if std::fs::metadata(&passwd).is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_fifo(&m.file_type())) {
                    let _ = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(passwd);
                }
            }
        };
        let others_go_on = |when: &str| {
            let asked = Instant::now();
            assert!(a.ok("GET", "/containers/other/top", "").contains("sleep"));
            let mut hello = open(&exec("other", "", "echo hello"));
            let mut said = String::new();
            hello.read_to_string(&mut said).unwrap();
            assert!(said.contains("hello"), "{said:?}");
            a.ok("POST", "/containers/create?name=new", &spec("exec sleep 100", ends));
            for request in ["new/start", "new/pause", "new/unpause", "new/stop?t=0"] {
                a.ok("POST", &format!("/containers/{request}"), "");
            }
            a.ok("DELETE", "/containers/new", "");
            assert!(asked.elapsed() < Duration::from_secs(5), "{when}: {:?}", asked.elapsed());
        };

        let mut reads = open(&exec("other", r#""AttachStdin":true,"#, "read word; echo $word; read more || echo end"));
        reads.write_all(b"first\n").unwrap();
        let slow = [exec("slow", "", "echo ran; exit 3"), exec("slow", r#""Tty":true,"#, "echo ran; exit 3"), exec("slow", "", "echo ran; exit 3")];
        let started: Vec<UnixStream> = slow.iter().map(|id| open(id)).collect();
        // Until the host waits no longer for one of them, which takes 10 s.
        let begun = Instant::now();
        std::thread::sleep(Duration::from_millis(500));
        others_go_on("beside three slow execs");
        // Its input ends, though the slow ones were cloned with that open.
        reads.shutdown(std::net::Shutdown::Write).unwrap();
        let mut said = String::new();
        reads.read_to_string(&mut said).unwrap();
        assert!(said.contains("first") && said.contains("end"), "{said:?}");
        assert!(begun.elapsed() < Duration::from_secs(9), "{:?}", begun.elapsed());
        let gone_on = Instant::now();
        std::thread::scope(|s| {
            let ran = s.spawn(|| {
                for (mut c, id) in started.into_iter().zip(&slow) {
                    let mut said = String::new();
                    c.read_to_string(&mut said).unwrap();
                    assert!(said.contains("ran"), "{said:?}");
                    let exec = a.ok("GET", &format!("/exec/{id}/json"), "");
                    assert!(exec.contains(r#""ExitCode":3"#), "{exec}");
                }
            });
            while !ran.is_finished() {
                let_go();
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        assert!(gone_on.elapsed() < Duration::from_secs(5), "{:?}", gone_on.elapsed());

        // The start of a container itself, with an exec that comes meanwhile.
        a.ok("POST", "/containers/slow/stop?t=0", "");
        std::thread::scope(|s| {
            let start = s.spawn(|| a.request("POST", "/containers/slow/start", b"").unwrap().0);
            std::thread::sleep(Duration::from_millis(500));
            others_go_on("beside a slow start");
            let early = s.spawn(|| {
                let mut said = String::new();
                open(&exec("slow", "", "echo ran")).read_to_string(&mut said).unwrap();
                said
            });
            std::thread::sleep(Duration::from_millis(300));
            assert!(!start.is_finished() && !early.is_finished());
            while !start.is_finished() || !early.is_finished() {
                let_go();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(start.join().unwrap(), 204);
            assert!(early.join().unwrap().contains("ran"));
        });
        for name in ["slow", "other"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        a.stop();
    });
}

/// Requests that change one container's networks at the same time, or remove
/// it meanwhile, ended the engine, and all it did for the others.
#[test]
fn a_containers_networks_changed_at_the_same_time_are_as_told() {
    in_namespaces("a_containers_networks_changed_at_the_same_time_are_as_told", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for net in ["home", "one", "two"] {
            a.ok("POST", "/networks/create", &format!(r#"{{"Name":"{net}"}}"#));
        }
        let on_home = |script: &str| spec(script, "").replace(r#""NetworkMode":"none""#, r#""NetworkMode":"home""#);
        a.ok("POST", "/containers/create?name=web", &on_home("while :; do n=; while read i _; do n=\\\"$n$i\\\"; done < /proc/net/dev; echo $n > /v/now; sleep 0.05; done"));
        a.ok("POST", "/containers/web/start", "");
        let change = |act: &str, net: &str, of: &str| {
            let (status, answer) = a.request("POST", &format!("/networks/{net}/{act}"), format!(r#"{{"Container":"{of}"}}"#).as_bytes()).expect("the engine is there");
            assert!([200, 403, 404, 409, 500].contains(&status), "{answer}");
        };
        let until = Instant::now() + Duration::from_secs(3);
        std::thread::scope(|s| {
            for (act, net) in [("connect", "home"), ("disconnect", "home"), ("connect", "one"), ("disconnect", "one"), ("connect", "two"), ("disconnect", "two"), ("connect", "two")] {
                s.spawn(move || {
                    while Instant::now() < until {
                        change(act, net, "web");
                    }
                });
            }
            for net in ["one", "two"] {
                s.spawn(move || {
                    while Instant::now() < until {
                        change("connect", net, "gone");
                    }
                });
            }
            s.spawn(|| {
                while Instant::now() < until {
                    a.ok("POST", "/containers/create?name=gone", &on_home("sleep 60"));
                    a.ok("DELETE", "/containers/gone?force=1", "");
                }
            });
        });
        let told = a.ok("GET", "/containers/web/json", "");
        let on = ["home", "one", "two"].iter().filter(|n| told.contains(&format!("\"{n}\":{{"))).count();
        std::thread::sleep(Duration::from_millis(300));
        let now = std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/now")).unwrap_or_else(|_| panic!("{:?}", std::fs::read_dir(Path::new(DATA).join("volumes")).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>())));
        assert_eq!(now.matches("eth").count(), on, "it has {now}, and {told}");
        a.ok("DELETE", "/containers/web?force=1", "");
        for net in ["home", "one", "two"] {
            a.ok("DELETE", &format!("/networks/{net}"), "");
        }
        a.stop();
    });
}

/// /etc/hosts had the address on the first network alone. As with Docker the
/// container's name has a line for each, while it is on that network.
#[test]
fn a_container_is_named_by_its_address_on_every_network() {
    in_namespaces("a_container_is_named_by_its_address_on_every_network", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for (i, net) in ["one", "two", "three"].iter().enumerate() {
            a.ok("POST", "/networks/create", &format!(r#"{{"Name":"{net}","IPAM":{{"Config":[{{"Subnet":"10.77.{i}.0/24"}}]}}}}"#));
        }
        let script = "while read l; do echo $l; done < /etc/hosts > /v/first; echo 10.9.9.9 mine >> /etc/hosts; while :; do while read l; do echo $l; done < /etc/hosts > /v/now; sleep 0.05; done";
        let on_two = r#""NetworkingConfig":{"EndpointsConfig":{"one":{},"two":{}}},"Hostname":"web.shop.test","#;
        a.ok("POST", "/containers/create?name=web", &spec(script, "").replace(r#""NetworkMode":"none""#, r#""NetworkMode":"one""#).replacen('{', &format!("{{{on_two}"), 1));
        a.ok("POST", "/containers/web/start", "");
        let named = |file: &str, expected: &str| {
            let read = || {
                let text = std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data").join(file)).unwrap_or_default();
                text.lines().filter_map(|l| l.strip_suffix(" web.shop.test web").or(l.strip_suffix(" mine"))).collect::<Vec<_>>().join(" ")
            };
            let until = Instant::now() + Duration::from_secs(3);
            while read() != expected && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(read(), expected);
        };
        named("first", "10.77.0.2 10.77.1.2");
        a.ok("POST", "/networks/three/connect", r#"{"Container":"web"}"#);
        named("now", "10.77.0.2 10.77.1.2 10.9.9.9 10.77.2.2");
        // What the container wrote stays.
        a.ok("POST", "/networks/two/disconnect", r#"{"Container":"web"}"#);
        named("now", "10.77.0.2 10.9.9.9 10.77.2.2");
        a.ok("DELETE", "/containers/web?force=1", "");
        for net in ["one", "two", "three"] {
            a.ok("DELETE", &format!("/networks/{net}"), "");
        }
        a.stop();
    });
}

/// A container on the default bridge kept the host's nameservers when it was
/// connected to another network, and found none of the names there.
#[test]
fn a_container_connected_to_a_network_finds_its_names() {
    in_namespaces("a_container_connected_to_a_network_finds_its_names", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/networks/create", r#"{"Name":"shop","IPAM":{"Config":[{"Subnet":"10.77.0.0/24"}]}}"#);
        let on = |net: &str, script: &str| spec(script, "").replace(r#""NetworkMode":"none""#, &format!(r#""NetworkMode":"{net}""#));
        let start = |name: &str, spec: &str| {
            a.ok("POST", &format!("/containers/create?name={name}"), spec);
            a.ok("POST", &format!("/containers/{name}/start"), "");
        };
        start("db", &on("shop", "sleep 60"));
        start("web", &on("bridge", "sleep 60"));
        // One that wrote its own file keeps it.
        start("own", &on("bridge", "echo nameserver 10.9.9.9 > /etc/resolv.conf; echo > /v/wrote; sleep 60"));
        while !Path::new(DATA).join("volumes/v/_data/wrote").exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = |name: &str| -> u32 {
            let told = a.ok("GET", &format!("/containers/{name}/json"), "");
            told.split_once(r#""Pid":"#).unwrap().1.split(',').next().unwrap().parse().unwrap()
        };
        let resolv = |name: &str| std::fs::read_to_string(format!("/proc/{}/root/etc/resolv.conf", pid(name))).unwrap();
        let before = resolv("web");
        assert!(!before.contains("127.0.0.11"), "{before}");
        for name in ["web", "own"] {
            a.ok("POST", "/networks/shop/connect", &format!(r#"{{"Container":"{name}"}}"#));
        }
        assert_eq!(resolv("own"), "nameserver 10.9.9.9\n");
        for start in ["connected", "restarted"] {
            assert!(resolv("web").starts_with("nameserver 127.0.0.11\n"), "{start}: {}", resolv("web"));
            assert_eq!(asks_for(pid("web"), "db"), [10, 77, 0, 2], "{start}");
            a.ok("POST", "/containers/web/restart?t=0", "");
        }
        for name in ["web", "own", "db"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        a.ok("DELETE", "/networks/shop", "");
        a.stop();
    });
}

/// `docker network connect --link` did nothing. The links of a create were
/// lines in /etc/hosts, which stayed as they were when the other container
/// came back with another address, and it had to run first. On a user-defined
/// network Docker's are names that the container's own DNS server looks up.
#[test]
fn a_link_on_a_network_follows_the_container_it_names() {
    in_namespaces("a_link_on_a_network_follows_the_container_it_names", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for (i, net) in ["shop", "back"].iter().enumerate() {
            a.ok("POST", "/networks/create", &format!(r#"{{"Name":"{net}","Internal":true,"IPAM":{{"Config":[{{"Subnet":"10.77.{i}.0/24"}}]}}}}"#));
        }
        let on_shop = spec("sleep 60", "").replace(r#""NetworkMode":"none""#, r#""NetworkMode":"shop""#);
        let start = |name: &str, spec: &str| {
            a.ok("POST", &format!("/containers/create?name={name}"), spec);
            a.ok("POST", &format!("/containers/{name}/start"), "");
        };
        let told = |name: &str| a.ok("GET", &format!("/containers/{name}/json"), "");
        let pid = |name: &str| -> u32 { told(name).split_once(r#""Pid":"#).unwrap().1.split(',').next().unwrap().parse().unwrap() };
        // Nobody is called db yet.
        start("web", &on_shop.replacen(r#""HostConfig":{"#, r#""HostConfig":{"Links":["db:store"],"#, 1));
        start("db", &on_shop);
        start("other", &on_shop);
        assert_eq!(asks_for(pid("web"), "store"), [10, 77, 0, 3]);
        assert_ne!(asks_for(pid("other"), "store"), [10, 77, 0, 3], "another container's link");

        a.ok("POST", "/networks/back/connect", r#"{"Container":"db"}"#);
        a.ok("POST", "/networks/back/connect", r#"{"Container":"other","EndpointConfig":{"Links":["db:behind"],"IPAMConfig":{"LinkLocalIPs":["169.254.34.68"]}}}"#);
        let state = told("other");
        assert!(state.contains(r#""Links":["db:behind"]"#) && state.contains(r#""LinkLocalIPs":["169.254.34.68"]"#), "{state}");
        let routes = || std::fs::read_to_string(format!("/proc/{}/net/fib_trie", pid("other"))).unwrap();
        for (run, db) in [("connected", 2), ("restarted", 2)] {
            assert_eq!(asks_for(pid("other"), "behind"), [10, 77, 1, db], "{run}");
            assert!(routes().contains("169.254.34.68"), "{run}: {}", routes());
            a.ok("POST", "/containers/other/restart?t=0", "");
        }

        // db comes back with another address.
        a.ok("POST", "/containers/db/stop?t=0", "");
        start("late", &on_shop);
        assert_eq!(asks_for(pid("late"), "late"), [10, 77, 0, 3]);
        a.ok("POST", "/containers/web/restart?t=0", "");
        a.ok("POST", "/containers/db/start", "");
        assert_eq!(asks_for(pid("web"), "store"), asks_for(pid("web"), "db"));
        assert_ne!(asks_for(pid("web"), "store"), [10, 77, 0, 3]);

        for (endpoint, why) in [(r#""Links":["db:"]"#, "invalid link: db:"), (r#""IPAMConfig":{"LinkLocalIPs":["10.1.2.3"]}"#, "invalid link local IP address: 10.1.2.3")] {
            let (status, said) = a.request("POST", "/networks/back/connect", format!(r#"{{"Container":"web","EndpointConfig":{{{endpoint}}}}}"#).as_bytes()).unwrap();
            assert!(status == 400 && said.contains(why), "{said}");
        }
        for name in ["web", "db", "other", "late"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        for net in ["shop", "back"] {
            a.ok("DELETE", &format!("/networks/{net}"), "");
        }
        a.stop();
    });
}

/// The default bridge has no DNS, so a link there is a line in /etc/hosts. It
/// kept the first address of a container that came back with another, and led
/// to whichever container had that one by then.
#[test]
fn a_link_on_the_default_bridge_follows_the_container_it_names() {
    in_namespaces("a_link_on_the_default_bridge_follows_the_container_it_names", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let bridged = spec("sleep 60", "").replace(r#""NetworkMode":"none""#, r#""NetworkMode":"bridge""#);
        let start = |name: &str, spec: &str| {
            a.ok("POST", &format!("/containers/create?name={name}"), spec);
            a.ok("POST", &format!("/containers/{name}/start"), "");
        };
        let told = |name: &str, key: &str| a.ok("GET", &format!("/containers/{name}/json"), "").split_once(&format!(r#""{key}":"#)).unwrap().1.split([',', '}']).next().unwrap().trim_matches('"').to_owned();
        start("db", &bridged);
        start("web", &bridged.replacen(r#""HostConfig":{"#, r#""HostConfig":{"Links":["db:store"],"#, 1));
        let linked = || {
            let hosts = std::fs::read_to_string(format!("/proc/{}/root/etc/hosts", told("web", "Pid"))).unwrap();
            hosts.lines().find(|l| l.contains("\tstore ")).unwrap().split('\t').next().unwrap().to_owned()
        };
        let first = told("db", "IPAddress");
        assert_eq!(linked(), first);
        a.ok("POST", "/containers/db/stop?t=0", "");
        start("other", &bridged);
        assert_eq!(told("other", "IPAddress"), first);
        a.ok("POST", "/containers/db/start", "");
        let second = told("db", "IPAddress");
        assert_ne!(second, first);
        assert_eq!(linked(), second);
        // It leaves the network and comes back while it runs.
        a.ok("POST", "/networks/bridge/disconnect", r#"{"Container":"db"}"#);
        start("late", &bridged);
        assert_eq!(told("late", "IPAddress"), second);
        a.ok("POST", "/networks/bridge/connect", r#"{"Container":"db"}"#);
        assert_ne!(told("db", "IPAddress"), second);
        assert_eq!(linked(), told("db", "IPAddress"));
        for name in ["web", "db", "other", "late"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        a.stop();
    });
}

/// The address that the DNS server in the network namespace of `pid` has for
/// `name`, a single label.
fn asks_for(pid: u32, name: &str) -> [u8; 4] {
    let query = [&[7, 7, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, name.len() as u8], name.as_bytes(), &[0, 0, 1, 0, 1]].concat();
    std::thread::spawn(move || {
        let ns = std::fs::File::open(format!("/proc/{pid}/ns/net")).unwrap();
        // SAFETY: only this thread, which ends here, enters the namespace.
        assert_eq!(unsafe { libc::setns(std::os::fd::AsRawFd::as_raw_fd(&ns), libc::CLONE_NEWNET) }, 0);
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        socket.send_to(&query, "127.0.0.11:53").unwrap();
        let mut answer = [0; 512];
        let n = socket.recv(&mut answer).expect("an answer");
        *answer[..n].last_chunk().unwrap()
    }).join().unwrap()
}

/// `docker network disconnect` refused a container's first network. Compose
/// takes the services off a network whose settings changed, to make it anew,
/// so its `up` failed there, with the services stopped.
#[test]
fn a_container_leaves_its_first_network() {
    in_namespaces("a_container_leaves_its_first_network", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let make = |net: &str, subnet: u8| a.ok("POST", "/networks/create", &format!(r#"{{"Name":"{net}","IPAM":{{"Config":[{{"Subnet":"10.77.{subnet}.0/24"}}]}}}}"#));
        let change = |act: &str, net: &str| a.ok("POST", &format!("/networks/{net}/{act}"), r#"{"Container":"web"}"#);
        let told = || {
            let told = a.ok("GET", "/containers/web/json", "");
            assert!(told.contains(r#""NetworkMode":"one""#), "as it was made: {told}");
            told
        };
        let port = |told: &str| told.split_once(r#""HostIp":"0.0.0.0","HostPort":""#).map(|(_, p)| p.split('"').next().unwrap().to_owned());
        make("one", 1);
        make("two", 2);
        let script = "while :; do while read l; do echo $l; done < /etc/hosts > /v/now; while read d; do case $d in *eth*) echo ${d%%:*};; esac; done < /proc/net/dev >> /v/now; sleep 0.05; done";
        a.ok("POST", "/containers/create?name=web", &spec(script, r#""Hostname":"web","#).replace(r#""NetworkMode":"none""#, r#""NetworkMode":"one","PortBindings":{"80/tcp":[{}]}"#));
        let has = |expected: &str| {
            let read = || {
                let text = std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/now")).unwrap_or_default();
                text.lines().filter_map(|l| l.strip_suffix(" web").or(Some(l).filter(|l| l.starts_with("eth")))).collect::<Vec<_>>().join(" ")
            };
            let until = Instant::now() + Duration::from_secs(3);
            while read() != expected && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(read(), expected);
        };
        // As Compose does with one that is stopped.
        change("disconnect", "one");
        assert!(told().contains(r#""Networks":{}"#), "{}", told());
        a.ok("DELETE", "/networks/one", "");
        make("one", 3);
        change("connect", "one");
        a.ok("POST", "/containers/web/start", "");
        has("10.77.3.2 eth0");
        let published = port(&told()).expect("its port is published");

        change("connect", "two");
        has("10.77.3.2 10.77.2.2 eth0 eth1");
        change("disconnect", "one");
        has("10.77.2.2 eth1");
        a.ok("DELETE", "/networks/one", "");
        assert_eq!(port(&told()), Some(published), "on the other network");
        assert!(told().contains(r#""IPAddress":"10.77.2.2""#) && !told().contains(r#""one":{"#), "{}", told());

        change("disconnect", "two");
        has("");
        assert_eq!(port(&told()), None);
        a.ok("DELETE", "/networks/two", "");
        a.ok("POST", "/containers/web/restart?t=0", "");
        assert!(told().contains(r#""Networks":{}"#) && told().contains(r#""Running":true"#), "{}", told());
        make("four", 4);
        change("connect", "four");
        has("10.77.4.2 eth0");
        assert!(port(&told()).is_some(), "{}", told());
        a.ok("DELETE", "/containers/web?force=1", "");
        a.ok("DELETE", "/networks/four", "");
        a.stop();
    });
}

/// Many a Compose file names the host by the default bridge's gateway,
/// 172.17.0.1. That address was there only while a container ran on the
/// default bridge, so a connection to it from another network timed out.
#[test]
fn the_default_bridge_is_there_beside_another_network() {
    in_namespaces("the_default_bridge_is_there_beside_another_network", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/networks/create", r#"{"Name":"shop"}"#);
        let told = a.ok("GET", "/networks/bridge", "");
        let gateway = told.split_once(r#""Gateway":""#).unwrap().1.split('"').next().unwrap();
        let is_there = || std::fs::read_to_string("/proc/net/fib_trie").unwrap().contains(&format!("|-- {gateway}\n"));
        let start = |name: &str, net: &str| {
            a.ok("POST", &format!("/containers/create?name={name}"), &spec("sleep 60", "").replace(r#""NetworkMode":"none""#, &format!(r#""NetworkMode":"{net}""#)));
            a.ok("POST", &format!("/containers/{name}/start"), "");
        };
        start("alone", "none");
        assert!(!is_there(), "nothing asked for a network yet");
        start("web", "shop");
        assert!(is_there(), "{gateway}");
        // A container on it takes the bridge as it is, and so does the next.
        start("old", "bridge");
        a.ok("DELETE", "/containers/old?force=1", "");
        a.ok("POST", "/containers/web/restart?t=0", "");
        assert!(is_there(), "{gateway} after the last container left it");
        a.stop();
    });
}

/// One name written before UTF-8 was usual, or cut in the middle of a
/// character as the kernel cuts a thread's name, and the whole file could not
/// be read: no user or group in it was known, and the process was not listed.
#[test]
fn a_file_that_is_not_utf_8_is_read() {
    in_namespaces("a_file_that_is_not_utf_8_is_read", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let until = |what: &str, met: &dyn Fn() -> bool| {
            let began = Instant::now();
            while !met() {
                assert!(began.elapsed() < WAIT, "{what}: {}", a.log());
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let accounts: [(&str, &[u8]); 2] = [
            ("etc/passwd", b"root:x:0:0:root:/root:/bin/sh\nj:x:1001:1001:J\xf6rg:/:/bin/sh\nweb:x:1000:1000::/home/web:/bin/sh\n"),
            ("etc/group", b"root:x:0:\nb\xfcro:x:2000:web\nweb:x:1000:\nextra:x:3000:\n"),
        ];
        let mut tar = tar::Builder::new(Vec::new());
        for (name, bytes) in accounts {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            tar.append_data(&mut header, name, bytes).unwrap();
        }
        let tar = tar.into_inner().unwrap();
        let script = r"while read k v; do case $k in Uid:|Groups:) echo $k $v;; esac; done < /proc/self/status; echo home $HOME; printf 'a\\377' > /proc/$$/comm; echo named; while :; do sleep 1; done";
        for (name, user, extra) in [("named", "web", ""), ("given", "1000", r#""GroupAdd":["extra"],"#)] {
            let made = spec(script, &format!(r#""User":"{user}","#)).replace(r#""NetworkMode""#, &format!(r#"{extra}"NetworkMode""#));
            a.ok("POST", &format!("/containers/create?name={name}"), &made);
            a.ok_with("PUT", &format!("/containers/{name}/archive?path=/"), &tar);
            a.ok("POST", &format!("/containers/{name}/start"), "");
        }
        for (name, groups) in [("named", "1000 2000"), ("given", "1000 2000 3000")] {
            let logs = || a.ok("GET", &format!("/containers/{name}/logs?stdout=1&stderr=1"), "");
            until(name, &|| logs().contains("named\n"));
            for line in ["Uid: 1000 1000 1000 1000".to_owned(), format!("Groups: {groups}"), "home /home/web".to_owned()] {
                assert!(logs().contains(&format!("{line}\n")), "{name}: {line}: {}", logs());
            }
            let top = a.ok("GET", &format!("/containers/{name}/top?ps_args=-eo%20pid,comm"), "");
            assert!(top.contains(r#""a?""#), "{top}");
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        // A resolv.conf that the container changed is its own, whatever it says.
        a.ok("POST", "/networks/create", r#"{"Name":"shop"}"#);
        let on_bridge = spec(r"printf '# \\377' > /etc/resolv.conf; sleep 60", "").replace(r#""NetworkMode":"none""#, r#""NetworkMode":"bridge""#);
        a.ok("POST", "/containers/create?name=own", &on_bridge);
        a.ok("POST", "/containers/own/start", "");
        let changed = || a.request("GET", "/containers/own/archive?path=/etc/resolv.conf", b"").unwrap().1.contains("# \u{fffd}");
        until("the container's own resolv.conf", &changed);
        a.ok("POST", "/networks/shop/connect", r#"{"Container":"own"}"#);
        assert!(changed());
        a.stop();
    });
}

/// A folder of devices was searched through its links. `--device /dev` led by
/// way of /dev/fd to /proc and round for ever, in the one process that every
/// command waits for.
#[test]
fn a_folder_of_devices_is_searched_without_its_links() {
    in_namespaces("a_folder_of_devices_is_searched_without_its_links", |daemon, scratch| {
        let (devices, empty) = (scratch.join("devices"), scratch.join("empty"));
        std::fs::create_dir_all(devices.join("sub")).unwrap();
        std::fs::create_dir(&empty).unwrap();
        let null = devices.join("sub/null");
        std::fs::write(&null, "").unwrap();
        mount("/dev/null", null.to_str().unwrap(), "", libc::MS_BIND, "");
        for name in ["one", "two", "sub/three"] {
            std::os::unix::fs::symlink(&devices, devices.join(name)).unwrap();
        }
        std::os::unix::fs::symlink("sub/null", devices.join("link")).unwrap();
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let script = "[ -c /d/sub/null ] && [ ! -e /d/one ] && [ ! -e /d/link ] && exit 7";
        let with = |folder: &Path| spec(script, "").replace(r#""NetworkMode""#, &format!(r#""Devices":[{{"PathOnHost":"{}","PathInContainer":"/d","CgroupPermissions":"rwm"}}],"NetworkMode""#, folder.display()));
        a.ok("POST", "/containers/create?name=web", &with(&devices));
        a.ok("POST", "/containers/web/start", "");
        let ended = a.ok("POST", "/containers/web/wait", "");
        assert!(ended.contains(r#""StatusCode":7"#), "{ended}");
        a.ok("POST", "/containers/create?name=none", &with(&empty));
        let (status, told) = a.request("POST", "/containers/none/start", b"").unwrap();
        assert!(status == 500 && told.contains("not a device node"), "{told}");
        a.stop();
    });
}

/// `ip netns exec` gives a program a /sys without the cgroup tree, and the
/// agent mounts it with the options that process 1's mounts show. One of those
/// at a folder whose name is not UTF-8 kept the engine from starting.
#[test]
fn an_engine_without_a_cgroup_tree_mounts_one() {
    in_namespaces("an_engine_without_a_cgroup_tree_mounts_one", |daemon, scratch| {
        let old = scratch.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        std::fs::create_dir(&old).unwrap();
        assert!(Command::new("mount").args(["-t", "tmpfs", "none"]).arg(&old).status().unwrap().success());
        let netns = scratch.join("netns");
        let body = r#"mount -t sysfs none /sys && [ ! -e /sys/fs/cgroup/cgroup.controllers ] && exec "$0" "$@""#;
        std::fs::write(&netns, format!("#!/bin/sh\nexec unshare -m sh -c '{body}' '{}' \"$@\"\n", daemon.display())).unwrap();
        std::fs::set_permissions(&netns, std::fs::Permissions::from_mode(0o755)).unwrap();
        let a = Engine::start(&netns, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("exit 3", ""));
        a.ok("POST", "/containers/web/start", "");
        let ended = a.ok("POST", "/containers/web/wait", "");
        assert!(ended.contains(r#""StatusCode":3"#), "{ended}");
        a.stop();
    });
}

/// An internal network is cut off, yet a published port of a container on it
/// was open to everyone who reaches the host. Docker publishes none there,
/// until the container is on another network too.
#[test]
fn a_port_is_not_published_from_an_internal_network() {
    in_namespaces("a_port_is_not_published_from_an_internal_network", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for (net, more) in [("closed", r#","Internal":true"#), ("shut", r#","Internal":true"#), ("open", "")] {
            a.ok("POST", "/networks/create", &format!(r#"{{"Name":"{net}"{more}}}"#));
        }
        let on = |net: &str| spec("sleep 60", "").replace(r#""NetworkMode":"none""#, &format!(r#""NetworkMode":"{net}","PortBindings":{{"80/tcp":[{{"HostPort":"8097"}}]}}"#));
        let change = |act: &str, net: &str| a.ok("POST", &format!("/networks/{net}/{act}"), r#"{"Container":"web"}"#);
        let is_open = |expected: bool, when: &str| {
            let (listed, told) = (a.ok("GET", "/containers/json", ""), a.ok("GET", "/containers/web/json", ""));
            let ports = told.split_once(r#""NetworkSettings":"#).unwrap().1;
            assert_eq!((listed.contains(r#""PublicPort":8097"#), ports.contains(r#""80/tcp":null"#)), (expected, !expected), "{when}: {listed} {ports}");
            assert!(told.contains(r#""PortBindings":{"80/tcp":[{"HostIp":"","HostPort":"8097"}]}"#), "as asked for, {when}: {told}");
        };
        a.ok("POST", "/containers/create?name=web", &on("closed"));
        a.ok("POST", "/containers/web/start", "");
        is_open(false, "on an internal network");
        change("connect", "shut");
        is_open(false, "on two internal networks");
        change("connect", "open");
        is_open(true, "on another network too");
        a.ok("POST", "/containers/web/restart?t=0", "");
        is_open(true, "after a restart");
        change("disconnect", "closed");
        is_open(true, "off the first network");
        change("disconnect", "open");
        is_open(false, "on an internal network alone again");
        // Nor does it hold the port that it doesn't have.
        a.ok("POST", "/containers/create?name=other", &on("open"));
        a.ok("POST", "/containers/other/start", "");
        a.stop();
    });
}

/// A container that ended while its commit began was refused, as one that is
/// not running can't be paused. Docker commits it.
#[test]
fn a_container_that_ends_as_it_is_committed_is_committed() {
    in_namespaces("a_container_that_ends_as_it_is_committed_is_committed", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for _ in 0..20 {
            a.ok("POST", "/containers/create?name=short", &spec("echo done > /made", ""));
            a.ok("POST", "/containers/short/start", "");
            a.ok("POST", "/commit?container=short&repo=made", "");
            a.ok("DELETE", "/containers/short?force=1", "");
        }
        a.stop();
    });
}

/// A health check that timed out left what its shell had started, and one
/// whose container was paused ran on beside the next: each time one more. A
/// container's end that killed its check counted as a failed one.
#[test]
fn health_checks_leave_nothing_running() {
    in_namespaces("health_checks_leave_nothing_running", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let checked = |timeout_ms: u32| format!(r#""Healthcheck":{{"Test":["CMD-SHELL","sleep 777; echo"],"Interval":100000000,"Timeout":{timeout_ms}000000}},"#);
        let checks = |name: &str| a.ok("GET", &format!("/containers/{name}/top"), "").matches(r#""sleep 777""#).count();
        a.ok("POST", "/containers/create?name=slow", &spec("sleep 60", &checked(200)));
        a.ok("POST", "/containers/create?name=paused", &spec("sleep 60", &checked(50_000)));
        for name in ["slow", "paused"] {
            a.ok("POST", &format!("/containers/{name}/start"), "");
        }
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(400));
            a.ok("POST", "/containers/paused/pause", "");
            a.ok("POST", "/containers/paused/unpause", "");
        }
        std::thread::sleep(Duration::from_millis(700));
        assert!(checks("slow") <= 1 && checks("paused") <= 1, "{} and {}", checks("slow"), checks("paused"));
        // What was left held the check's output open, and the next one up.
        let slow = a.ok("GET", "/containers/slow/json", "");
        let streak: u32 = slow.split(r#""FailingStreak":"#).nth(1).and_then(|r| r.split(',').next()).unwrap().parse().unwrap();
        assert!(streak >= 3, "{slow}");
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(300));
            a.ok("POST", "/containers/paused/restart?t=0", "");
        }
        let health = a.ok("GET", "/containers/paused/json", "");
        assert!(health.contains(r#""FailingStreak":0"#) && health.contains(r#""Log":[]"#), "{health}");
        for name in ["slow", "paused"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        a.stop();
    });
}

/// `docker rm -f` of several containers sent some `destroy` ahead of its
/// container's `die`, as a restart could send `start`.
#[test]
fn the_events_of_containers_that_end_together_keep_their_order() {
    in_namespaces("the_events_of_containers_that_end_together_keep_their_order", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for _ in 0..4 {
            std::thread::scope(|s| {
                for i in 0..24 {
                    let a = &a;
                    s.spawn(move || {
                        a.ok("POST", &format!("/containers/create?name=c{i}"), &spec("sleep 60", ""));
                        a.ok("POST", &format!("/containers/c{i}/start"), "");
                        a.ok("DELETE", &format!("/containers/c{i}?force=1"), "");
                    });
                }
            });
        }
        // The last 512 are kept.
        let events = a.ok("GET", &format!("/events?since=1&until={}", now_secs() + 1), "");
        let mut last: BTreeMap<String, String> = BTreeMap::new();
        for line in events.lines().filter(|l| l.contains(r#""Type":"container""#)) {
            let of = |key: &str| line.split(&format!("\"{key}\":\"")).nth(1).and_then(|r| r.split('"').next()).unwrap().to_owned();
            let (id, action) = (of("ID"), of("Action"));
            let before = last.insert(id, action.clone());
            if let Some(before) = before {
                let wanted = match action.as_str() {
                    "start" => "create",
                    "kill" => "start",
                    "die" => "kill",
                    "destroy" => "die",
                    other => panic!("{other}"),
                };
                assert_eq!(before, wanted, "ahead of {action}");
            }
        }
        assert!(last.len() >= 48 && last.values().all(|l| l == "destroy"), "{last:?}");
        a.stop();
    });
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// `docker compose up`, `docker compose logs -f` and `docker stats` each hold
/// a connection for every container: with 256 of them, no command worked.
#[test]
fn a_command_works_beside_hundreds_of_followed_logs() {
    in_namespaces("a_command_works_beside_hundreds_of_followed_logs", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "ctrs-real-many");
        let mut following = Vec::new();
        for _ in 0..400 {
            let mut conn = UnixStream::connect(&a.socket).unwrap();
            conn.write_all(b"GET /events HTTP/1.1\r\nHost: ctrs\r\n\r\n").unwrap();
            following.push(conn);
        }
        for conn in &mut following {
            conn.read_exact(&mut [0; 12]).expect("each is served");
        }
        a.ok("GET", "/containers/json", "");
        a.stop();
    });
}

/// Containers that share an unnamed volume by `--volumes-from`, as a CI
/// runner's do. It stayed for good when the one it was made for went first,
/// which `docker rm -v a b` leaves to chance.
#[test]
fn an_unnamed_volume_goes_with_the_last_that_uses_it() {
    in_namespaces("an_unnamed_volume_goes_with_the_last_that_uses_it", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "ctrs-real-shared");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let own = r#"{"Image":"shell","Cmd":["true"],"Volumes":{"/data":{}},"HostConfig":{"NetworkMode":"none"}}"#;
        let its = r#"{"Image":"shell","Cmd":["true"],"HostConfig":{"NetworkMode":"none","VolumesFrom":["own"]}}"#;
        let over = r#"{"Image":"shell","Cmd":["true"],"HostConfig":{"NetworkMode":"none","VolumesFrom":["own"],"Tmpfs":{"/data":""}}}"#;
        let volumes = || a.ok("GET", "/volumes", "").matches(r#""Mountpoint""#).count();
        a.ok("POST", "/containers/create?name=own", own);
        a.ok("POST", "/containers/create?name=its", its);
        a.ok("POST", "/containers/create?name=over", over);
        a.ok("DELETE", "/containers/own?v=1", "");
        assert_eq!(volumes(), 1, "the second container uses it");
        a.ok("DELETE", "/containers/its?v=1", "");
        assert_eq!(volumes(), 0, "nothing uses it now");
        a.ok("DELETE", "/containers/over?v=1", "");

        a.ok("POST", "/containers/create?name=own", own);
        a.ok("POST", "/containers/create?name=over", over);
        a.ok("DELETE", "/containers/own", "");
        a.ok("DELETE", "/containers/over?v=1", "");
        assert_eq!(volumes(), 1, "it was kept, and is not this container's");
        a.stop();
    });
}

/// A host may give the engine no memory controller, as a container or a
/// session of its own often does. What asks for no limit works there.
#[test]
fn what_sets_no_limit_needs_no_controller() {
    in_namespaces("what_sets_no_limit_needs_no_controller", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "ctrs-real-limits");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=c", &spec("exec sleep 60", "").replace("\"NetworkMode\"", "\"ShmSize\":33554432,\"NetworkMode\""));
        a.ok("POST", "/containers/c/start", "");
        a.ok("POST", "/containers/c/update", r#"{"RestartPolicy": {"Name": "unless-stopped"}}"#);
        let now = a.ok("GET", "/containers/c/json", "");
        assert!(now.contains(r#""ShmSize":33554432"#) && now.contains("unless-stopped"), "{now}");
        a.ok("DELETE", "/containers/c?force=1", "");
        a.stop();
    });
}

/// The agent was killed while an exec began in a frozen container, which here
/// is the group above it, as the agent refuses an exec in one that a commit
/// has paused: the program stood still with the agent's connection open, so the
/// engine waited for the agent's answers for good, with every request.
#[test]
fn an_agent_that_is_gone_is_noticed_whoever_holds_its_connection() {
    in_namespaces("an_agent_that_is_gone_is_noticed_whoever_holds_its_connection", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "ctrs-real-orphan");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("sleep 100", ""));
        a.ok("POST", "/containers/web/start", "");
        let web = a.ok("GET", "/containers/web/json", "");
        let pid: u32 = web.split_once("\"Pid\":").unwrap().1.split(',').next().unwrap().trim().parse().unwrap();
        let group = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let group = Path::new("/sys/fs/cgroup").join(group.trim().rsplit_once(":/").unwrap().1);
        let exec = a.ok("POST", "/containers/web/exec", r#"{"Cmd":["/bin/sleep","1"]}"#);
        let id = exec.split_once("\"Id\":\"").unwrap().1.split('"').next().unwrap().to_owned();
        let before = programs(&group);
        // It outlives this test: thawed however the test ends.
        struct Frozen(PathBuf);
        impl Drop for Frozen {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "0");
            }
        }
        let above = Frozen(group.parent().unwrap().join("cgroup.freeze"));
        std::fs::write(&above.0, "1").unwrap();
        let mut start = UnixStream::connect(&a.socket).unwrap();
        write!(start, "POST /exec/{id}/start HTTP/1.1\r\nHost: ctrs\r\nContent-Length: 17\r\n\r\n{{\"Detach\": false}}").unwrap();
        let deadline = Instant::now() + WAIT;
        while programs(&group) == before {
            assert!(Instant::now() < deadline, "the exec did not begin\n{}", a.log());
            std::thread::sleep(Duration::from_millis(5));
        }
        let agent: libc::pid_t = std::fs::read_to_string(Path::new(DATA).join("agent.lock")).unwrap().trim().parse().unwrap();
        // SAFETY: signalling the agent of the daemon this test started, in a
        // pid namespace of its own.
        unsafe { libc::kill(agent, libc::SIGKILL) };
        // What is asked at that moment fails, and the next request starts another.
        let deadline = Instant::now() + WAIT;
        while a.request("POST", "/containers/create?name=next", spec("echo", "").as_bytes()).expect("an answer").0 != 201 {
            assert!(Instant::now() < deadline, "{}", a.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(above);
        a.ok("POST", "/containers/next/start", "");
        a.ok("POST", "/containers/next/wait", "");
        a.stop();
    });
}

/// How many processes a control group and those below it have.
fn programs(group: &Path) -> usize {
    let own = std::fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default().lines().count();
    own + std::fs::read_dir(group).unwrap().flatten().filter(|e| e.path().is_dir()).map(|e| programs(&e.path())).sum::<usize>()
}

/// A sparse file, as a database or a disk image is, shrinks so far that the
/// commit's image was refused at each start, saved and loaded too: what was
/// in it was lost with the container.
#[test]
fn a_commit_of_a_large_sparse_file_can_be_run() {
    in_namespaces("a_commit_of_a_large_sparse_file_can_be_run", |daemon, scratch| {
        const HOLE: u64 = 1200 << 20;
        let a = Engine::start(daemon, scratch, "ctrs-real-sparse");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=big", &spec("echo", ""));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_path("disk").unwrap();
        header.set_size(512);
        header.set_mode(0o644);
        (header.set_uid(0), header.set_gid(0), header.set_mtime(0));
        let gnu = header.as_gnu_mut().unwrap();
        gnu.sparse[0].offset.copy_from_slice(format!("{HOLE:011o}\0").as_bytes());
        gnu.sparse[0].numbytes.copy_from_slice(format!("{:011o}\0", 512).as_bytes());
        gnu.realsize.copy_from_slice(format!("{:011o}\0", HOLE + 512).as_bytes());
        header.set_cksum();
        let mut tar = tar::Builder::new(Vec::new());
        tar.append(&header, &[b'k'; 512][..]).unwrap();
        a.ok_with("PUT", "/containers/big/archive?path=/", &tar.into_inner().unwrap());
        a.ok("POST", "/commit?container=big&repo=shell", "");
        a.ok("DELETE", "/containers/big?force=1&v=1", "");
        a.ok("POST", "/containers/create?name=again", &spec("[ -s /disk ] && echo there", ""));
        a.ok("POST", "/containers/again/start", "");
        a.ok("POST", "/containers/again/wait", "");
        let logs = a.ok("GET", "/containers/again/logs?stdout=1&stderr=1", "");
        assert!(logs.contains("there"), "{logs}");
        a.stop();
    });
}

/// After Ctrl-C a commit went on to the end, with the container paused.
#[test]
fn a_commit_ends_with_its_client() {
    in_namespaces("a_commit_ends_with_its_client", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let fill = "x=0123456789abcdef; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do x=$x$x; done; for i in $(echo 1 2 3 4 5 6 7 8) $(echo a b c d e f g h); do echo $x$x$x$x$x$x$x$x >> /big; done; echo > /v/full; sleep 60";
        a.ok("POST", "/containers/create?name=web", &spec(fill, ""));
        a.ok("POST", "/containers/web/start", "");
        let until = |what: &str, is: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !is() {
                assert!(started.elapsed() < WAIT, "never {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
            started.elapsed()
        };
        until("full", &|| a.request("GET", "/containers/web/archive?path=/v/full", b"").unwrap().0 == 200);
        let paused = || a.ok("GET", "/containers/web/json", "").contains(r#""Paused":true"#);
        let mut client = UnixStream::connect(&a.socket).unwrap();
        client.write_all(b"POST /commit?container=web&repo=half HTTP/1.1\r\nHost: ctrs\r\nContent-Length: 0\r\n\r\n").unwrap();
        until("paused", &paused);
        drop(client);
        let took = until("running again", &|| !paused());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(a.request("GET", "/images/half/json", b"").unwrap().0, 404, "made for no one, in {took:?}");
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// A client that detached or lost its connection ended the input of a server
/// started with `docker run -di`, which then ended or took no more commands.
#[test]
fn a_client_that_leaves_ends_no_input_but_its_own() {
    in_namespaces("a_client_that_leaves_ends_no_input_but_its_own", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for (once, says) in [("false", "got one\ngot two\n"), ("true", "got one\nend\n")] {
            let script = "while read x; do echo got $x; done; echo end; sleep 60";
            a.ok("POST", "/containers/create?name=server", &spec(script, &format!(r#""OpenStdin":true,"StdinOnce":{once},"#)));
            a.ok("POST", "/containers/server/start", "");
            for said in ["one\n", "two\n"] {
                let mut client = UnixStream::connect(&a.socket).unwrap();
                client.set_read_timeout(Some(WAIT)).unwrap();
                client.write_all(b"POST /containers/server/attach?stream=1&stdin=1&stdout=1 HTTP/1.1\r\nHost: ctrs\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 0\r\n\r\n").unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    client.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                client.write_all(said.as_bytes()).unwrap();
                drop(client);
                std::thread::sleep(Duration::from_millis(300));
            }
            let logs = a.request("GET", "/containers/server/logs?stdout=1", b"").unwrap().1;
            let lines: String = logs.lines().filter_map(|l| l.find("got ").or_else(|| l.find("end")).map(|at| format!("{}\n", &l[at..]))).collect();
            assert_eq!(lines, says, "StdinOnce {once}");
            a.ok("DELETE", "/containers/server?force=1", "");
        }
        a.stop();
    });
}

/// `docker rmi` and `docker image prune` said "No space left on device":
/// what makes room needed some.
#[test]
fn an_image_can_be_removed_from_a_full_disk() {
    in_namespaces("an_image_can_be_removed_from_a_full_disk", |daemon, scratch| {
        let disk = scratch.join("a");
        std::fs::create_dir(&disk).unwrap();
        mount("tmpfs", disk.to_str().unwrap(), "tmpfs", 0, "size=64m");
        let a = Engine::start(daemon, scratch, "a");
        let shell = shell();
        for name in ["one", "two"] {
            a.ok_with("POST", &format!("/images/create?fromSrc=-&repo={name}"), &shell);
            let mut rest = std::fs::File::options().create(true).append(true).open(disk.join("rest")).unwrap();
            // Down to the last byte: a smaller part may still fit.
            for part in [1 << 20, 4096, 1] {
                while rest.write_all(&vec![1; part]).is_ok() {}
            }
            let (status, answer) = a.request("POST", "/volumes/create", br#"{"Name":"v"}"#).unwrap();
            assert!(status == 500 && answer.contains("No space left"), "{answer}");
            match name {
                "one" => a.ok("DELETE", "/images/one", ""),
                _ => a.ok("POST", "/images/prune?filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D", ""),
            };
            assert_eq!(std::fs::read_dir(disk.join("blobs/sha256")).unwrap().count(), 0, "its files are gone");
            std::fs::remove_file(disk.join("rest")).unwrap();
        }
        a.stop();
    });
}

/// A program that ends well at once, started again by its policy, was run
/// ten times a second for as long as its container was there.
#[test]
fn a_program_that_ends_well_at_once_is_started_less_and_less_often() {
    in_namespaces("a_program_that_ends_well_at_once_is_started_less_and_less_often", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=job", &spec("echo >> /v/runs", "").replace(r#""HostConfig":{"#, r#""HostConfig":{"RestartPolicy":{"Name":"always"},"#));
        a.ok("POST", "/containers/job/start", "");
        std::thread::sleep(Duration::from_millis(2500));
        // At 0, 0.1, 0.3, 0.7 and 1.5 seconds; the next is at 3.1.
        let runs = std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/runs")).unwrap().lines().count();
        assert!((2..=5).contains(&runs), "{runs} runs in 2.5 seconds");
        a.ok("DELETE", "/containers/job?force=1", "");
        a.stop();
    });
}

/// `docker stats` and `docker top` of a container that starts and ends all
/// the while: the guest was asked for one it did not have yet, or no
/// longer, and the answer was an error, which ended a stats stream.
#[test]
fn a_container_that_comes_and_goes_is_no_error_to_stats_and_top() {
    in_namespaces("a_container_that_comes_and_goes_is_no_error_to_stats_and_top", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=busy", &spec("sleep 100", ""));
        let over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..60 {
                    a.ok("POST", "/containers/busy/start", "");
                    a.ok("POST", "/containers/busy/stop?t=0", "");
                }
                over.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            while !over.load(std::sync::atomic::Ordering::SeqCst) {
                a.ok("GET", "/containers/busy/stats?stream=0&one-shot=1", "");
                let (status, body) = a.request("GET", "/containers/busy/top", b"").expect("an answer");
                assert!(status == 200 || status == 409, "top: {status} {body}");
            }
        });
        a.stop();
    });
}

/// A created container's new volume has the image's files, for whoever uses
/// it first, and those that were deleted since don't come back.
#[test]
fn a_new_volume_has_the_images_files_from_the_create_on() {
    in_namespaces("a_new_volume_has_the_images_files_from_the_create_on", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let files = || {
            let mut names: Vec<String> = std::fs::read_dir(Path::new(DATA).join("volumes/v/_data")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        let at_bin = |script: &str| spec(script, "").replace("v:/v", "v:/bin");
        a.ok("POST", "/containers/create?name=data", &at_bin("exit"));
        assert_eq!(files(), ["sh", "sleep"]);
        a.ok("POST", "/containers/create?name=user", &spec("echo mine > /v/mine", ""));
        a.ok("POST", "/containers/user/start", "");
        a.ok("POST", "/containers/user/wait", "");
        a.ok("POST", "/containers/data/start", "");
        a.ok("POST", "/containers/data/wait", "");
        assert_eq!(files(), ["mine", "sh", "sleep"]);
        for file in files() {
            std::fs::remove_file(Path::new(DATA).join("volumes/v/_data").join(file)).unwrap();
        }
        // It has no shell now, and says so.
        let _ = a.request("POST", "/containers/data/start", b"");
        assert_eq!(files(), [""; 0]);
        a.stop();
    });
}

/// Ctrl-C and service managers signal the agent as well as the daemon, which
/// stops the containers in order. The agent must not end them before that.
#[test]
fn a_signal_for_the_whole_group_leaves_the_containers_to_the_daemon() {
    in_namespaces("a_signal_for_the_whole_group_leaves_the_containers_to_the_daemon", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let waits = "trap 'echo asked > /v/asked; exit' TERM; echo up > /v/up; while :; do sleep 0.1; done";
        a.ok("POST", "/containers/create?name=web", &spec(waits, ""));
        a.ok("POST", "/containers/web/start", "");
        let file = |name: &str| Path::new(DATA).join("volumes/v/_data").join(name).exists();
        let started = Instant::now();
        while !file("up") {
            assert!(started.elapsed() < WAIT, "it never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        let agent: i32 = std::fs::read_to_string(Path::new(DATA).join("agent.lock")).unwrap().trim().parse().unwrap();
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: signals a process of this test's own PID namespace.
            assert_eq!(unsafe { libc::kill(agent, signal) }, 0);
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(a.ok("GET", "/containers/web/json", "").contains(r#""Status":"running""#) && !file("asked"));
        a.stop();
        assert!(file("asked"), "the container was ended without its stop signal");
    });
}

/// `docker restart` of a `--rm` container deleted it with all it had
/// written, and failed with "No such container".
#[test]
fn a_restart_keeps_a_container_that_goes_with_its_exit() {
    in_namespaces("a_restart_keeps_a_container_that_goes_with_its_exit", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let runs = |times: usize| {
            let started = Instant::now();
            while std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/runs")).unwrap_or_default().lines().count() < times {
                assert!(started.elapsed() < WAIT, "it did not run {times} times");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let counts = "echo >> /kept; while read l; do echo >> /v/runs; done < /kept; trap exit TERM; while :; do sleep 0.1; done";
        a.ok("POST", "/containers/create?name=web", &spec(counts, "").replace(r#""HostConfig":{"#, r#""HostConfig":{"AutoRemove":true,"#));
        a.ok("POST", "/containers/web/start", "");
        runs(1);
        // One line, then two: what the first run wrote is there. Again with
        // a stop that has to kill it.
        a.ok("POST", "/containers/web/restart", "");
        runs(3);
        a.ok("POST", "/containers/web/restart?signal=CONT&t=0", "");
        runs(6);
        // At the same time, each stops what another has just started.
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| a.ok("POST", "/containers/web/restart?t=0", ""));
            }
        });
        runs(10);
        a.ok("POST", "/containers/web/stop", "");
        let started = Instant::now();
        while a.request("GET", "/containers/web/json", b"").unwrap().0 != 404 {
            assert!(started.elapsed() < WAIT, "its exit no longer deletes it");
            std::thread::sleep(Duration::from_millis(5));
        }
        let left = || std::fs::read_dir(Path::new(DATA).join("containers")).unwrap().count();
        while left() != 0 {
            assert!(started.elapsed() < WAIT, "its files are still there");
            std::thread::sleep(Duration::from_millis(5));
        }
        a.stop();
    });
}

/// A request that changes nothing, or that the engine can't follow, was
/// answered as if it had been done.
#[test]
fn a_request_that_does_nothing_is_not_answered_as_done() {
    in_namespaces("a_request_that_does_nothing_is_not_answered_as_done", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("trap exit TERM; while :; do sleep 0.1; done", ""));
        let says = |path: &str, status: u16, why: &str| {
            let (got, said) = a.request("POST", path, b"{}").unwrap();
            assert!(got == status && said.contains(why), "{path}: {got} {said}");
        };
        says("/containers/web/stop", 304, "");
        a.ok("POST", "/containers/web/start", "");
        for act in ["stop", "restart"] {
            says(&format!("/containers/web/{act}?t=1s"), 500, r#"strconv.Atoi: parsing \"1s\": invalid syntax"#);
        }
        says("/containers/web/wait?condition=stopped", 400, r#"invalid condition: \"stopped\""#);
        says("/containers/web/resize?h=x&w=80", 400, r#"invalid resize height \"x\": invalid syntax"#);
        assert!(a.ok("GET", "/containers/web/json", "").contains(r#""RestartCount":0"#));
        // An exec made in time for a container that has since been paused
        // hung, and so did its client.
        let exec = || a.ok("POST", "/containers/web/exec", r#"{"Cmd":["true"],"AttachStdout":true}"#).split('"').nth(3).unwrap().to_owned();
        let (first, second) = (exec(), exec());
        a.ok("POST", "/containers/web/pause", "");
        let info = a.ok("GET", "/info", "");
        assert!(info.contains(r#""ContainersPaused":1,"ContainersRunning":0,"#), "{info}");
        says(&format!("/exec/{first}/start"), 409, "is paused, unpause the container before exec");
        a.ok("POST", "/containers/web/unpause", "");
        a.ok("POST", &format!("/exec/{first}/start"), "{}");
        says(&format!("/exec/{first}/start"), 409, &format!("exec command {first} has already run"));
        a.ok("POST", "/containers/web/stop", "");
        says(&format!("/exec/{second}/start"), 409, "is not running");
        says("/containers/web/stop", 304, "");
        // These were made as if nothing had been asked for.
        for asked in [r#""ConfigOnly":true"#, r#""ConfigFrom":{"Network":"other"}"#, r#""Ingress":true"#, r#""Scope":"swarm""#] {
            let (got, said) = a.request("POST", "/networks/create", format!(r#"{{"Name":"net",{asked}}}"#).as_bytes()).unwrap();
            assert!(got == 400 && said.contains("Ctrs has no "), "{got} {said}");
        }
        a.ok("POST", "/networks/create", r#"{"Name":"net","ConfigOnly":false,"ConfigFrom":{"Network":""},"Ingress":false,"Scope":"local"}"#);
        // Docker's own networks, `--network default` among their names: a new
        // `default` was made, and no container could be put on it.
        for name in ["default", "bridge", "host", "none"] {
            let (got, said) = a.request("POST", "/networks/create", format!(r#"{{"Name":"{name}"}}"#).as_bytes()).unwrap();
            assert!(got == 403 && said.contains(&format!("operation is not permitted on predefined {name} network")), "{got} {said}");
        }
        a.stop();
    });
}

/// A `--rm` container whose restart ends it for good stayed: its next run was
/// over before the restart was, or could not be started.
#[test]
fn a_restart_leaves_no_container_that_goes_with_its_exit() {
    in_namespaces("a_restart_leaves_no_container_that_goes_with_its_exit", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let goes = |more: &str| format!(r#""HostConfig":{{"AutoRemove":true,{more}"#);
        let up = Path::new(DATA).join("volumes/v/_data/up");
        let is_up = || {
            let started = Instant::now();
            while !up.exists() {
                assert!(started.elapsed() < WAIT, "it never ran");
                std::thread::sleep(Duration::from_millis(1));
            }
            std::fs::remove_file(&up).unwrap();
        };
        let once = "if [ -e /kept ]; then exit 0; fi; echo > /kept; echo > /v/up; while :; do sleep 0.1; done";
        for _ in 0..40 {
            a.ok("POST", "/containers/create?name=web", &spec(once, "").replace(r#""HostConfig":{"#, &goes("")));
            a.ok("POST", "/containers/web/start", "");
            is_up();
            a.ok("POST", "/containers/web/restart?t=0", "");
            let started = Instant::now();
            while a.request("GET", "/containers/web/json", b"").unwrap().0 != 404 {
                assert!(started.elapsed() < WAIT / 10, "it stays: {}", a.ok("GET", "/containers/web/json", ""));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // What it mounts has gone by the time it is to start again.
        let source = scratch.join("source");
        std::fs::create_dir(&source).unwrap();
        let mounts = goes(&format!(r#""Mounts":[{{"Type":"bind","Source":"{}","Target":"/m"}}],"#, source.display()));
        a.ok("POST", "/containers/create?name=web", &spec(once, "").replace(r#""HostConfig":{"#, &mounts));
        a.ok("POST", "/containers/web/start", "");
        is_up();
        std::fs::remove_dir(&source).unwrap();
        let (status, said) = a.request("POST", "/containers/web/restart?t=0", b"").unwrap();
        assert!(status == 400 && said.contains("bind source path does not exist"), "{status} {said}");
        assert_eq!(a.request("GET", "/containers/web/json", b"").unwrap().0, 404, "it stays");
        a.stop();
    });
}

/// `--read-only` left /etc/hosts, /etc/resolv.conf and /etc/hostname open,
/// and `--cap-add ALL` gave back what `--cap-drop` had taken.
#[test]
fn a_container_is_kept_from_what_it_may_not_do() {
    in_namespaces("a_container_is_kept_from_what_it_may_not_do", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let own = scratch.join("own");
        std::fs::write(&own, "").unwrap();
        let tries = "for f in hosts resolv.conf hostname; do (echo x >> /etc/$f) 2> /dev/null && echo $f >> /v/open; done; (echo x > /x) 2> /dev/null && echo root >> /v/open; \
                     while read k v; do [ $k = CapEff: ] && echo $v > /v/caps; done < /proc/self/status; echo > /v/done";
        let v = Path::new(DATA).join("volumes/v/_data");
        let runs = |host: &str| {
            a.ok("POST", "/containers/create?name=web", &spec(tries, "").replace(r#""HostConfig":{"#, &format!(r#""HostConfig":{{"AutoRemove":true,{host}"#)));
            a.ok("POST", "/containers/web/start", "");
            let started = Instant::now();
            while !v.join("done").exists() || a.request("GET", "/containers/web/json", b"").unwrap().0 != 404 {
                assert!(started.elapsed() < WAIT, "it never ended");
                std::thread::sleep(Duration::from_millis(5));
            }
            let open = std::fs::read_to_string(v.join("open")).unwrap_or_default();
            let caps = std::fs::read_to_string(v.join("caps")).unwrap();
            for name in ["open", "caps", "done"] {
                let _ = std::fs::remove_file(v.join(name));
            }
            (open, u64::from_str_radix(caps.trim(), 16).unwrap())
        };
        assert_eq!(runs("").0, "hosts\nresolv.conf\nhostname\nroot\n");
        assert_eq!(runs(r#""ReadonlyRootfs":true,"#).0, "");
        // A file mounted there is as writable as it was asked for.
        let mounts = format!(r#""ReadonlyRootfs":true,"Mounts":[{{"Type":"bind","Source":"{}","Target":"/etc/hosts"}}],"#, own.display());
        assert_eq!(runs(&mounts).0, "hosts\n");
        assert_eq!(std::fs::read_to_string(&own).unwrap(), "x\n");
        const SYS_ADMIN: u64 = 1 << 21;
        assert_ne!(runs(r#""CapAdd":["ALL"],"#).1 & SYS_ADMIN, 0);
        assert_eq!(runs(r#""CapAdd":["ALL"],"CapDrop":["SYS_ADMIN"],"#).1 & SYS_ADMIN, 0);
        // Its working directory is made before its root is closed.
        let body = spec("pwd > /v/done", r#""WorkingDir":"/new/deep","#).replace(r#""HostConfig":{"#, r#""HostConfig":{"ReadonlyRootfs":true,"#);
        a.ok("POST", "/containers/create?name=web", &body);
        a.ok("POST", "/containers/web/start", "");
        assert!(a.ok("POST", "/containers/web/wait", "").contains(r#""StatusCode":0"#));
        assert_eq!(std::fs::read_to_string(v.join("done")).unwrap(), "/new/deep\n");
        a.ok("DELETE", "/containers/web", "");
        // What is mounted over /etc hid the names of the container.
        std::fs::remove_file(&own).unwrap();
        std::fs::create_dir(&own).unwrap();
        for (over, seen) in [
            (r#""Tmpfs":{"/etc":""}"#.to_owned(), "/etc/hostname /etc/hosts /etc/resolv.conf\n"),
            (format!(r#""Mounts":[{{"Type":"bind","Source":"{}","Target":"/etc","ReadOnly":true}}]"#, own.display()), "/etc/*\n"),
            (format!(r#""Mounts":[{{"Type":"bind","Source":"{}","Target":"/etc"}}]"#, own.display()), "/etc/hostname /etc/hosts /etc/resolv.conf\n"),
        ] {
            a.ok("POST", "/containers/create?name=web", &spec("echo /etc/* > /v/done; while read h; do set -- $h; echo $1 >> /v/done; done < /etc/hosts", "").replace(r#""Binds""#, &format!(r#"{over},"Binds""#)));
            a.ok("POST", "/containers/web/start", "");
            a.ok("POST", "/containers/web/wait", "");
            let done = std::fs::read_to_string(v.join("done")).unwrap();
            assert!(done.starts_with(seen) && done.contains("127.0.0.1") == seen.contains("hosts"), "{over}: {done}");
            a.ok("DELETE", "/containers/web", "");
        }
        a.stop();
    });
}

/// A volume that nothing used yet was in use with -1 bytes, as was one that
/// is on no disk of ours, and a container was listed in fewer words.
#[test]
fn a_disk_is_listed_as_docker_lists_it() {
    in_namespaces("a_disk_is_listed_as_docker_lists_it", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/volumes/create", r#"{"Name":"unused"}"#);
        a.ok("POST", "/volumes/create", r#"{"Name":"elsewhere","DriverOpts":{"type":"tmpfs","device":"tmpfs"}}"#);
        a.ok("POST", "/containers/create?name=web", &spec("cd /v; exit 3", ""));
        a.ok("POST", "/containers/web/start", "");
        a.ok("POST", "/containers/web/wait", "");
        let listed = a.ok("GET", "/containers/json?all=1", "");
        let command = r#""Command":"/bin/sh -c 'cd /v; exit 3'""#;
        let disk = a.ok("GET", "/system/df", "");
        for list in [&listed, &disk] {
            assert!(list.contains(command) && list.contains(r#""Status":"Exited (3) "#) && list.contains(r#""Destination":"/v""#), "{list}");
        }
        assert!(disk.contains(r#""Name":"unused""#) && !disk.contains("elsewhere") && !disk.contains(r#""Size":-1"#), "{disk}");
        assert!(disk.contains(r#""RefCount":0,"Size":0"#) || disk.contains(r#""Size":0,"RefCount":0"#), "{disk}");
        // A prune said that it freed nothing, whatever it took.
        a.ok("POST", "/containers/create?name=writer", &spec("i=0; while [ $i -lt 99999 ]; do i=$((i + 1)); echo 0123456789; done > /v/a", ""));
        a.ok("POST", "/containers/writer/start", "");
        a.ok("POST", "/containers/writer/wait", "");
        a.ok("POST", "/containers/prune", "");
        let pruned = a.ok("POST", "/volumes/prune?filters=%7B%22all%22:%5B%22true%22%5D%7D", "");
        let freed: u64 = pruned.split(r#""SpaceReclaimed":"#).nth(1).and_then(|n| n.split(['}', ',']).next()).unwrap().parse().unwrap();
        assert!((1_099_989..1_300_000).contains(&freed), "{pruned}");
        a.stop();
    });
}

/// What Docker refuses in a create, or takes in another way.
#[test]
fn a_create_is_read_as_docker_reads_it() {
    in_namespaces("a_create_is_read_as_docker_reads_it", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let create = |body: &str| a.request("POST", "/containers/create?name=web", body.as_bytes()).unwrap();
        let host = |more: &str| spec("exit 0", "").replace(r#""Binds":["v:/v"]"#, more);
        for (body, why) in [
            // Mounted over the root before it was entered: it was not seen.
            (host(r#""Binds":["/tmp:/"]"#), "invalid specification: destination can't be '/'"),
            (host(r#""Binds":["v:/.."]"#), "invalid specification: destination can't be '/'"),
            (host(r#""Mounts":[{"Type":"bind","Source":"/tmp","Target":"/"}]"#), r#"invalid mount config for type \"bind\": invalid specification: destination can't be '/'"#),
            (host(r#""Tmpfs":{"/":""}"#), "destination can't be '/'"),
            // The second hid the first.
            (host(r#""Binds":["v:/v","w:/v/"]"#), "Duplicate mount point: /v"),
            (host(r#""Binds":["v:/v"],"Tmpfs":{"/v":""}"#), "Duplicate mount point: /v"),
            (host(r#""Binds":["v:/v"],"Mounts":[{"Type":"volume","Source":"w","Target":"/v"}]"#), "Duplicate mount point: /v"),
            // Another folder was mounted, at another place, and writable.
            (host(r#""Binds":["/tmp\t/etc:/v:ro"]"#), r#"invalid mount \"/tmp\\t/etc\": ctrs can't mount a path that has a tab in it"#),
            (host(r#""Mounts":[{"Type":"bind","Source":"/tmp","Target":"/v\tw"}]"#), "that has a tab in it"),
            (host(r#""Mounts":[{"Type":"image","Source":"shell","Target":"/v\tw"}]"#), "that has a tab in it"),
            (host(r#""Tmpfs":{"/v":"size=1m\t"}"#), "that has a tab in it"),
            (spec("exit 0", r#""Volumes":{"/v\tw":{}},"#), "that has a tab in it"),
            (spec("exit 0", r#""WorkingDir":"src","#), "the working directory 'src' is invalid, it needs to be an absolute path"),
            (spec("exit 0", r#""Env":["=x"],"#), "invalid environment variable: =x"),
        ] {
            let (status, said) = create(&body);
            assert!(status == 400 && said.contains(why), "{body}: {status} {said}");
        }
        // What these asked for was left out without a word, and a list in the
        // place of an object ended the engine.
        for (body, why) in [
            ("[]".to_owned(), "cannot unmarshal array into Go value of type CreateRequest"),
            (host(r#""ReadonlyRootfs":"true""#), "cannot unmarshal string into Go struct field HostConfig.HostConfig.ReadonlyRootfs of type bool"),
            (host(r#""Binds":"v:/v""#), "cannot unmarshal string into Go struct field HostConfig.HostConfig.Binds of type []string"),
            // A 404 had the CLI pull the image, and say that it is not there.
            (host("").replace(r#""NetworkMode":"none","#, r#""NetworkMode":"container:gone""#), "No such container: gone"),
            (host(r#""Links":["gone:db"]"#).replace(r#""NetworkMode":"none","#, ""), "could not get container for gone: No such container: gone"),
            (host(r#""VolumesFrom":["gone:z,ro"]"#), "No such container: gone"),
            (host(r#""VolumesFrom":["gone:nocopy"]"#), "invalid mode: nocopy"),
            (host(r#""Mounts":[{"Type":"tmpfs","Source":"x","Target":"/t"}]"#), r#"invalid mount config for type \"tmpfs\": field Source must not be specified"#),
        ] {
            let (status, said) = create(&body);
            assert!(status == 400 && said.contains(why), "{body}: {status} {said}");
        }
        // As the list of containers names one, and as Go finds a field.
        a.ok("POST", "/containers/create?name=web", &host(r#""readonlyrootfs":true"#));
        assert!(a.ok("GET", "/containers//web/json", "").contains(r#""ReadonlyRootfs":true"#));
        a.ok("DELETE", "/containers/web", "");
        // An empty entrypoint is none, a user may be left out before the
        // group, and paths may go up and down.
        let program = r#""Entrypoint":[""],"User":":0","WorkingDir":"/v/../v/./","#;
        a.ok("POST", "/containers/create?name=web", &spec("echo $PWD > in", program).replace("v:/v", "v:/w/../v/"));
        a.ok("POST", "/containers/web/start", "");
        assert!(a.ok("POST", "/containers/web/wait", "").contains(r#""StatusCode":0"#));
        assert_eq!(std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/in")).unwrap(), "/v\n");
        a.ok("DELETE", "/containers/web", "");
        a.stop();
    });
}

/// A prune took a filter that it couldn't read for none, or for the other
/// of its two values, and removed everything.
#[test]
fn a_prune_removes_nothing_when_it_cannot_read_its_filter() {
    in_namespaces("a_prune_removes_nothing_when_it_cannot_read_its_filter", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("exit 0", ""));
        a.ok("POST", "/networks/create", r#"{"Name":"front"}"#);
        let prune = |kind: &str, filters: &str| a.request("POST", &format!("/{kind}/prune?filters={}", filters.replace('"', "%22").replace('{', "%7B").replace('}', "%7D")), b"").unwrap();
        for (kind, filters) in [
            ("containers", r#"{"until":[24]}"#),
            ("containers", r#"{"label":{"keep":"no"}}"#),
            ("networks", r#"{"until":[24]}"#),
            ("volumes", r#"{"all":["true","false"]}"#),
        ] {
            let (status, said) = prune(kind, filters);
            assert!(status == 400 && said.contains("invalid filter"), "{kind} {filters}: {status} {said}");
        }
        a.ok("GET", "/networks/front", "");
        assert_eq!(prune("containers", r#"{"until":["24h"]}"#).0, 200);
        a.ok("DELETE", "/containers/web", "");
        // What `docker image prune --filter dangling=false` sends.
        let (status, said) = prune("images", r#"{"dangling":{"false":true,"true":true}}"#);
        assert!(status == 400 && said.contains("invalid filter 'dangling=[false true]'"), "{status} {said}");
        a.ok("GET", "/images/shell/json", "");
        a.stop();
    });
}

/// An engine that started before the network was up gave every container a
/// public resolver from then on, and none the host's search domains. On the
/// host's network its /etc/hosts and its name were missing too.
#[test]
fn containers_know_the_names_that_their_host_knows() {
    in_namespaces("containers_know_the_names_that_their_host_knows", |daemon, scratch| {
        let (resolv, hosts) = (scratch.join("resolv"), scratch.join("hosts"));
        std::fs::write(&resolv, "").unwrap();
        std::fs::write(&hosts, "127.0.0.1 localhost\n10.4.4.4 onhost.example\n").unwrap();
        // With systemd it is a link to a file in /run, which is empty here.
        if let Ok(link) = std::fs::read_link("/etc/resolv.conf") {
            let file = Path::new("/etc").join(link);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::File::create(file).unwrap();
        }
        mount(resolv.to_str().unwrap(), "/etc/resolv.conf", "", libc::MS_BIND, "");
        mount(hosts.to_str().unwrap(), "/etc/hosts", "", libc::MS_BIND, "");
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/networks/create", r#"{"Name":"own"}"#);
        // What a file in a new container on `net` has.
        let has = |file: &str, net: &str, more: &str| {
            let host = format!(r#""NetworkMode":"{net}"{more}"#);
            a.ok("POST", "/containers/create?name=c", &spec(&format!("while read -r l; do echo $l; done < {file} > /v/has"), "").replace(r#""NetworkMode":"none""#, &host));
            a.ok("POST", "/containers/c/start", "");
            a.ok("POST", "/containers/c/wait", "");
            a.ok("DELETE", "/containers/c", "");
            std::fs::read_to_string(Path::new(DATA).join("volumes/v/_data/has")).unwrap()
        };
        assert_eq!(has("/etc/resolv.conf", "bridge", ""), "nameserver 1.1.1.1\n");
        let up = "search tail.example\nnameserver 127.0.0.1\nnameserver 192.0.2.53\n";
        std::fs::write(&resolv, up).unwrap();
        assert_eq!(has("/etc/resolv.conf", "bridge", ""), "nameserver 192.0.2.53\nsearch tail.example\n");
        assert_eq!(has("/etc/resolv.conf", "own", ""), "nameserver 127.0.0.11\nsearch tail.example\noptions ndots:0\n");
        assert_eq!(has("/etc/resolv.conf", "own", r#","DnsSearch":["."]"#), "nameserver 127.0.0.11\n");
        assert_eq!(has("/etc/resolv.conf", "host", ""), up);
        assert!(has("/etc/hosts", "host", "").contains("10.4.4.4 onhost.example"));
        assert!(!has("/etc/hosts", "host", r#","ExtraHosts":["x:1.2.3.4"]"#).contains("onhost"));
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(has("/etc/hostname", "host", ""), name);
        // The first line with a name is the one that counts.
        let given = has("/etc/hosts", "bridge", r#","ExtraHosts":["host.docker.internal:10.1.2.3"]"#);
        assert_eq!(given.lines().filter(|l| l.contains("host.docker.internal")).collect::<Vec<_>>(), ["10.1.2.3 host.docker.internal"], "{given}");
        a.ok("DELETE", "/networks/own", "");
        a.stop();
    });
}

/// A port published on the host's network was taken by the engine before the
/// program could open it. Docker drops it there, and says so.
#[test]
fn a_program_on_the_hosts_network_has_its_published_port() {
    in_namespaces("a_program_on_the_hosts_network_has_its_published_port", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let publishes = |net: &str| spec("sleep 60", "").replace(r#""NetworkMode":"none""#, &format!(r#""NetworkMode":"{net}","PortBindings":{{"8099/tcp":[{{"HostPort":"8099"}}]}}"#));
        let said = a.ok("POST", "/containers/create?name=web", &publishes("host"));
        assert!(said.contains("Published ports are discarded when using host network mode"), "{said}");
        a.ok("POST", "/containers/web/start", "");
        std::net::TcpListener::bind("0.0.0.0:8099").expect("its port is free for it");
        let told = a.ok("GET", "/containers/web/json", "");
        assert!(told.contains(r#""Ports":{}"#) && told.contains(r#""PortBindings":{"8099/tcp""#), "{told}");
        // Without a network there is nothing to publish, which is no error.
        a.ok("POST", "/containers/create?name=alone", &publishes("none"));
        a.ok("POST", "/containers/alone/start", "");
        for name in ["web", "alone"] {
            a.ok("DELETE", &format!("/containers/{name}?force=1"), "");
        }
        a.stop();
    });
}

/// Of restarts of one container at the same time, some never returned: they
/// waited for the end of the run that another had started.
#[test]
fn restarts_at_the_same_time_all_end() {
    in_namespaces("restarts_at_the_same_time_all_end", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/containers/create?name=web", &spec("sleep 60", ""));
        a.ok("POST", "/containers/web/start", "");
        let started = Instant::now();
        for _ in 0..5 {
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| a.ok("POST", "/containers/web/restart?t=0", ""));
                }
            });
            assert!(a.ok("GET", "/containers/web/json", "").contains(r#""Status":"running""#));
        }
        assert!(started.elapsed() < WAIT / 2, "{:?}", started.elapsed());
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// What a health check that takes too long had said until then was left out
/// of its result.
#[test]
fn a_health_check_that_times_out_shows_what_it_said() {
    in_namespaces("a_health_check_that_times_out_shows_what_it_said", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let check = r#""Healthcheck":{"Test":["CMD-SHELL","echo asking; exec sleep 60"],"Interval":50000000,"Timeout":300000000},"#;
        a.ok("POST", "/containers/create?name=web", &spec("sleep 60", check));
        a.ok("POST", "/containers/web/start", "");
        let started = Instant::now();
        loop {
            let state = a.ok("GET", "/containers/web/json", "");
            if state.contains(r#""ExitCode":-1"#) {
                assert!(state.contains(r#""Output":"Health check exceeded timeout (300ms): asking\n""#), "{state}");
                break;
            }
            assert!(started.elapsed() < WAIT, "{state}");
            std::thread::sleep(Duration::from_millis(5));
        }
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// The program ran until it was found that its port is taken, and was killed
/// then, in the middle of what a database does first.
#[test]
fn a_program_whose_port_is_taken_never_runs() {
    in_namespaces("a_program_whose_port_is_taken_never_runs", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let other = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = other.local_addr().unwrap().port();
        let publishes = spec("echo ran > /v/ran; sleep 60", "").replace("\"NetworkMode\":\"none\"", &format!(r#""NetworkMode":"bridge","PortBindings":{{"80/tcp":[{{"HostPort":"{port}"}}]}}"#));
        a.ok("POST", "/containers/create?name=web", &publishes);
        let ran = Path::new(DATA).join("volumes/v/_data/ran");
        for _ in 0..20 {
            let (status, said) = a.request("POST", "/containers/web/start", b"").unwrap();
            assert!(status == 500 && said.contains(&format!("Bind for 0.0.0.0:{port} failed: port is already allocated")), "{status} {said}");
            assert!(!ran.exists(), "the program ran");
        }
        let state = a.ok("GET", "/containers/web/json", "");
        assert!(state.contains(r#""Status":"created""#) && state.contains(r#""ExitCode":128"#), "{state}");
        drop(other);
        a.ok("POST", "/containers/web/start", "");
        let started = Instant::now();
        while !ran.exists() {
            assert!(started.elapsed() < WAIT, "it never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// A program that an exec leaves running holds its output open. The exec
/// ends all the same, as on Docker, and the program can go on writing. A
/// health check that leaves one is still a success.
#[test]
fn an_exec_ends_although_a_program_it_started_runs_on() {
    in_namespaces("an_exec_ends_although_a_program_it_started_runs_on", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let health = r#""Healthcheck":{"Test":["CMD-SHELL","sleep 300 & exit 0"],"Interval":100000000},"#;
        a.ok("POST", "/containers/create?name=busy", &spec("exec sleep 300", health));
        a.ok("POST", "/containers/busy/start", "");
        let state = a.ok("GET", "/containers/busy/json", "");
        assert!(state.contains(r#""Running":true"#), "{state}\n{}", a.ok("GET", "/containers/busy/logs?stdout=1&stderr=1", ""));

        let exec = |script: &str| {
            let made = a.ok("POST", "/containers/busy/exec", &format!(r#"{{"Cmd":["/bin/sh","-c","{script}"],"AttachStdout":true,"AttachStderr":true}}"#));
            let id = made.split("\"Id\":\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
            let started = Instant::now();
            let said = a.ok("POST", &format!("/exec/{id}/start"), r#"{"Detach":false}"#);
            (said, a.ok("GET", &format!("/exec/{id}/json"), ""), started.elapsed())
        };
        let (said, ended, took) = exec("(sleep 4; echo late; echo again; echo on > /v/on; sleep 300) & echo hi; exit 4");
        assert!(took < Duration::from_secs(4), "it took {took:?}");
        assert!(said.contains("hi\n") && !said.contains("late"), "{said}");
        assert!(ended.contains(r#""ExitCode":4"#) && ended.contains(r#""Running":false"#), "{ended}");
        let (on, _, _) = exec("while ! [ -s /v/on ]; do sleep 0.1; done; cat() { read -r word < $1; echo $word; }; cat /v/on");
        assert!(on.contains("on\n"), "{on}");

        let deadline = Instant::now() + WAIT;
        while !a.ok("GET", "/containers/busy/json", "").contains(r#""Status":"healthy""#) {
            assert!(Instant::now() < deadline, "it never was healthy");
            std::thread::sleep(Duration::from_millis(100));
        }
        a.ok("DELETE", "/containers/busy?force=1", "");
        a.stop();
    });
}

/// dockerode takes another code than Docker's 200 for a failure, so its
/// `network.connect` and `disconnect` failed though they had been done.
#[test]
fn what_has_nothing_to_say_answers_with_dockers_code() {
    in_namespaces("what_has_nothing_to_say_answers_with_dockers_code", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        a.ok("POST", "/networks/create", r#"{"Name":"one"}"#);
        a.ok("POST", "/containers/create?name=web", &spec("sleep 60", "").replace("\"NetworkMode\":\"none\"", "\"NetworkMode\":\"bridge\""));
        a.ok("POST", "/containers/web/start", "");
        let exec = a.ok("POST", "/containers/web/exec", r#"{"Cmd":["/bin/sh","-c","sleep 5"],"Tty":true}"#);
        let exec = exec.split("\"Id\":\"").nth(1).unwrap().split('"').next().unwrap();
        for (path, body) in [
            ("/networks/one/connect", r#"{"Container":"web"}"#),
            ("/networks/one/disconnect", r#"{"Container":"web"}"#),
            ("/containers/web/resize?h=24&w=80", ""),
            (&format!("/exec/{exec}/start"), r#"{"Detach":true,"Tty":true}"#),
            (&format!("/exec/{exec}/resize?h=24&w=80"), ""),
        ] {
            let (status, answer) = a.request("POST", path, body.as_bytes()).unwrap();
            assert!(status == 200 && answer.contains("Content-Length: 0\r\n") && answer.ends_with("\r\n\r\n"), "{path}: {answer}");
        }
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// The `docker` command looks for the detach keys itself, and libraries leave
/// it to the engine, where they went to the shell. And a client that starts a
/// terminal's exec without saying `Tty` reads frames, as Docker sends it.
#[test]
fn a_library_detaches_from_a_terminal_and_reads_frames_where_docker_sends_them() {
    in_namespaces("a_library_detaches_from_a_terminal_and_reads_frames_where_docker_sends_them", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let script = "while read x; do echo got $x; done; sleep 60";
        a.ok("POST", "/containers/create?name=web", &spec(script, r#""Tty":true,"OpenStdin":true,"StdinOnce":true,"#));
        a.ok("POST", "/containers/web/start", "");
        let open = |path: &str, body: &str| {
            let mut client = UnixStream::connect(&a.socket).unwrap();
            client.set_read_timeout(Some(WAIT)).unwrap();
            write!(client, "POST {path} HTTP/1.1\r\nHost: ctrs\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                client.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            (client, String::from_utf8(head).unwrap())
        };
        let exec = |tty: bool, more: &str, script: &str| {
            let made = a.ok("POST", "/containers/web/exec", &format!(r#"{{"Cmd":["/bin/sh","-c","{script}"],"AttachStdin":true,"AttachStdout":true,"AttachStderr":true,"Tty":{tty}{more}}}"#));
            made.split("\"Id\":\"").nth(1).unwrap().split('"').next().unwrap().to_owned()
        };
        let rest = |mut client: UnixStream| {
            let mut said = Vec::new();
            client.read_to_end(&mut said).unwrap();
            String::from_utf8(said).unwrap()
        };

        for (path, keys) in [("/containers/web/attach?stream=1&stdin=1&stdout=1", "\x10\x11"), ("/containers/web/attach?stream=1&stdin=1&stdout=1&detachKeys=ctrl-a,x", "\x01x")] {
            let (mut client, head) = open(path, "");
            assert!(head.contains("application/vnd.docker.raw-stream"), "{head}");
            client.write_all(b"\x10one\n").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            client.write_all(keys.as_bytes()).unwrap();
            let said = rest(client);
            assert!(said.contains("got \u{10}one\r\n"), "{said:?}");
            assert!(a.ok("GET", "/containers/web/json", "").contains(r#""Running":true"#));
        }
        for more in ["", r#","DetachKeys":"ctrl-a,x""#] {
            let id = exec(true, more, "read x; echo got $x; sleep 60");
            let (mut client, _) = open(&format!("/exec/{id}/start"), r#"{"Tty":true}"#);
            client.write_all(if more.is_empty() { b"\x10\x11" } else { b"\x01x" }).unwrap();
            assert!(!rest(client).contains("got"));
            assert!(a.ok("GET", &format!("/exec/{id}/json"), "").contains(r#""Running":true"#));
        }
        let events = a.ok("GET", &format!("/events?since=1&until={}", now_secs() + 1), "");
        assert_eq!((events.matches(r#""Action":"detach""#).count(), events.matches(r#""Action":"exec_detach""#).count()), (2, 2), "{events}");

        for (made, asked, kind, says) in [
            (true, false, "multiplexed", "\u{1}\0\0\0\0\0\0\u{5}out\r\n"),
            (true, true, "raw", "out\r\n"),
            (false, false, "multiplexed", "\u{1}\0\0\0\0\0\0\u{4}out\n"),
            (false, true, "raw", "out\n"),
        ] {
            let (client, head) = open(&format!("/exec/{}/start", exec(made, "", "echo out")), &format!(r#"{{"Tty":{asked}}}"#));
            assert!(head.contains(&format!("application/vnd.docker.{kind}-stream")), "{head}");
            assert_eq!(rest(client), says, "made with {made}, asked with {asked}");
        }
        a.ok("DELETE", "/containers/web?force=1", "");
        a.stop();
    });
}

/// `docker network create "my net"` was refused, and so was a Compose file with
/// an IPv6 subnet and no `enable_ipv6`, which Docker takes without the subnet.
#[test]
fn a_network_is_made_as_docker_makes_it() {
    in_namespaces("a_network_is_made_as_docker_makes_it", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        for (name, path) in [("my net", "my%20net"), ("team/web", "team/web"), ("é", "%C3%A9")] {
            a.ok("POST", "/networks/create", &format!(r#"{{"Name":"{name}"}}"#));
            assert!(a.ok("GET", &format!("/networks/{path}"), "").contains(&format!(r#""Name":"{name}""#)));
            a.ok("POST", "/containers/create?name=web", &spec("sleep 60", "").replace(r#""NetworkMode":"none""#, &format!(r#""NetworkMode":"{name}""#)));
            a.ok("POST", "/containers/web/start", "");
            a.ok("POST", &format!("/networks/{path}/disconnect"), r#"{"Container":"web"}"#);
            a.ok("POST", &format!("/networks/{path}/connect"), r#"{"Container":"web"}"#);
            let state = a.ok("GET", "/containers/web/json", "");
            assert!(state.contains(&format!(r#""Networks":{{"{name}":{{"#)) && state.contains(r#""Running":true"#), "{state}");
            a.ok("DELETE", "/containers/web?force=1", "");
            a.ok("DELETE", &format!("/networks/{path}"), "");
        }
        let (status, why) = a.request("POST", "/networks/create", br#"{"Name":" "}"#).unwrap();
        assert!(status == 400 && why.contains("invalid name: name is empty"), "{why}");
        a.ok("POST", "/networks/create", r#"{"Name":"both","IPAM":{"Config":[{"Subnet":"10.77.0.0/24"},{"Subnet":"2001:db8:1::/64"}]}}"#);
        let made = a.ok("GET", "/networks/both", "");
        assert!(made.contains(r#""EnableIPv6":false"#) && made.contains("10.77.0.0/24") && !made.contains("2001:db8"), "{made}");
        a.stop();
    });
}

/// Libraries attach with `logs` for what a program said before, and without
/// `stream` when that is all they want: docker-py's `attach(logs=True)` never
/// came back, and nobody was ever sent what was said before.
#[test]
fn an_attach_that_asks_for_the_log_gets_it() {
    in_namespaces("an_attach_that_asks_for_the_log_gets_it", |daemon, scratch| {
        let a = Engine::start(daemon, scratch, "a");
        a.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
        let body = |answer: String| answer.split_once("\r\n\r\n").unwrap().1.to_owned();
        a.ok("POST", "/containers/create?name=past", &spec("echo out; echo err >&2", ""));
        a.ok("POST", "/containers/past/start", "");
        a.ok("POST", "/containers/past/wait", "");
        for (asked, says) in [
            ("logs=1&stdout=1&stderr=1", "\u{1}\0\0\0\0\0\0\u{4}out\n\u{2}\0\0\0\0\0\0\u{4}err\n"),
            ("logs=1&stdout=1&stream=0", "\u{1}\0\0\0\0\0\0\u{4}out\n"),
            ("stdout=1&stderr=1", ""),
        ] {
            assert_eq!(body(a.ok("POST", &format!("/containers/past/attach?{asked}"), "")), says, "{asked}");
        }

        a.ok("POST", "/containers/create?name=now", &spec("echo before; while ! [ -s /v/go ]; do sleep 0.05; done; echo after", ""));
        a.ok("POST", "/containers/now/start", "");
        let started = Instant::now();
        while !a.ok("GET", "/containers/now/logs?stdout=1", "").contains("before") {
            assert!(started.elapsed() < WAIT, "it said nothing");
            std::thread::sleep(Duration::from_millis(5));
        }
        a.ok("POST", "/containers/now/pause", "");
        let (status, why) = a.request("POST", "/containers/now/attach?stream=1&stdout=1", b"").unwrap();
        assert!(status == 409 && why.contains("container now is paused, unpause the container before attach"), "{why}");
        a.ok("POST", "/containers/now/unpause", "");
        std::thread::scope(|s| {
            let attached = s.spawn(|| body(a.ok("POST", "/containers/now/attach?logs=1&stream=1&stdout=1", "")));
            std::thread::sleep(Duration::from_millis(500));
            std::fs::write(Path::new(DATA).join("volumes/v/_data/go"), "go\n").unwrap();
            assert_eq!(attached.join().unwrap(), "\u{1}\0\0\0\0\0\0\u{7}before\n\u{1}\0\0\0\0\0\0\u{6}after\n");
        });
        a.stop();
    });
}

fn owned_data(daemon: &Path, scratch: &Path) {
    let start = |name: &str| Engine::start(daemon, scratch, name);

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
    hand_over(&why);
    assert_eq!(restored.runs(5), "runs 5 5");
    restored.stop();
    let restored = start("restored");
    assert_eq!(restored.runs(6), "runs 6 6");
    restored.stop();
    assert!(unrecorded.iter().all(|dir| dir.join("upper/newer").exists()));

    // Without the file the data is its own again, and what it has no record
    // of goes.
    std::fs::remove_file(OWNER).unwrap();
    let restored = start("restored");
    assert_eq!(restored.runs(7), "runs 7 7");
    restored.stop();
    assert!(!unrecorded.iter().any(|dir| dir.exists()));
    let b = start("b");
    b.is_refused(&scratch.join("restored"));
    b.stop();
}

fn unowned_data(daemon: &Path, scratch: &Path) {
    let start = |name: &str| Engine::start(daemon, scratch, name);
    // As a release from before owners leaves things.
    let without_owner = |names: &[&str]| {
        let _ = std::fs::remove_file(OWNER);
        for name in names {
            let _ = std::fs::remove_file(scratch.join(name).join("engine.id"));
        }
    };
    let empty = || {
        std::fs::remove_file(OWNER).unwrap();
        for of in ["containers", "layers", "volumes"] {
            std::fs::remove_dir_all(Path::new(DATA).join(of)).unwrap();
        }
    };
    let a = start("a");
    a.make_container();
    assert_eq!(a.runs(1), "runs 1 1");
    a.stop();
    without_owner(&["a"]);
    let data = everything();

    // A data directory that was never used, however often it is tried.
    for _ in 0..2 {
        let b = start("b");
        let why = b.is_refused(&scratch.join("b"));
        assert!(why.contains("this engine never ran with its records in"), "{why}");
        b.ok("POST", "/volumes/create", r#"{"Name":"v"}"#);
        b.ok("DELETE", "/volumes/v", "");
        b.stop();
        assert_eq!(everything(), data);
    }

    // The upgrade of the engine that made it.
    let a = start("a");
    assert_eq!(a.runs(2), "runs 2 2");
    a.stop();

    // The same without its console log, which somebody deleted, or which the
    // engine had only just set aside when it died; and one that was refused
    // before its records were restored. Its container says that it is its own.
    let (console, before) = (scratch.join("a/vm-console.log"), scratch.join("a/vm-console.log.prev"));
    let lost: [&dyn Fn(); 3] = [
        &|| {
            std::fs::remove_file(&console).unwrap();
            std::fs::remove_file(&before).unwrap();
        },
        &|| std::fs::rename(&console, &before).unwrap(),
        &|| std::fs::write(scratch.join("a/engine.doubt"), "new").unwrap(),
    ];
    for (n, lose) in lost.iter().enumerate() {
        without_owner(&["a"]);
        lose();
        let a = start("a");
        assert_eq!(a.runs(n + 3), format!("runs {0} {0}", n + 3));
        a.stop();
        assert!(!scratch.join("a/engine.doubt").exists());
    }

    // One that was used, and had its containers deleted by the other: the
    // data is b's now, and a must not take it back. Not even once a has
    // forgotten the containers that did not match.
    empty();
    let b = start("b");
    b.make_container();
    assert_eq!(b.runs(1), "runs 1 1");
    b.stop();
    without_owner(&["a", "b"]);
    let data = everything();
    let mut why = String::new();
    for _ in 0..2 {
        let a = start("a");
        why = a.is_refused(&scratch.join("a"));
        assert!(why.contains("and none of those they do"), "{why}");
        let _ = a.request("DELETE", "/containers/keep", b"");
        a.stop();
        assert_eq!(everything(), data);
    }
    let b = start("b");
    assert_eq!(b.runs(2), "runs 2 2");
    b.stop();

    // Handed over as the refusal says, it deletes nothing. Without the file
    // the data is a's own, and what a has no record of goes.
    without_owner(&["b"]);
    let theirs = everything().into_keys().find(|p| p.starts_with("containers/")).unwrap();
    hand_over(&why);
    let a = start("a");
    a.ok("POST", "/ctrs/wake", "");
    a.stop();
    assert!(everything().contains_key(&theirs));
    std::fs::remove_file(OWNER).unwrap();
    let a = start("a");
    a.ok("POST", "/ctrs/wake", "");
    a.stop();
    assert!(!everything().contains_key(&theirs));

    // Power lost with a `--rm` container running, which is in no records, and
    // then again just as the engine made its console log.
    empty();
    let c = start("c");
    c.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
    c.ok("POST", "/containers/create?name=busy", &spec("read _", r#""OpenStdin":true,"#).replace(r#""HostConfig":{"#, r#""HostConfig":{"AutoRemove":true,"#));
    c.ok("POST", "/containers/busy/start", "");
    c.lose_power();
    without_owner(&["c"]);
    std::fs::rename(scratch.join("c/vm-console.log"), scratch.join("c/vm-console.log.prev")).unwrap();
    let left = std::fs::read_dir(Path::new(DATA).join("containers")).unwrap().count();
    assert_eq!(left, 1);
    let c = start("c");
    c.make_container();
    assert_eq!(c.runs(1), "runs 1 1");
    c.stop();
    assert_eq!(std::fs::read_dir(Path::new(DATA).join("containers")).unwrap().count(), 1);
}

/// Does what a refusal says hands the data over.
fn hand_over(why: &str) {
    let command = why.split("hand them over with: ").nth(1).and_then(|rest| rest.split(". That").next()).unwrap();
    assert!(Command::new("sh").args(["-c", command]).status().unwrap().success(), "{command}");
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

fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong, options: &str) {
    let c = |s: &str| CString::new(s).unwrap();
    let (source, at, kind, options) = (c(source), c(target), c(kind), c(options));
    // SAFETY: valid NUL-terminated strings.
    let r = unsafe { libc::mount(source.as_ptr(), at.as_ptr(), kind.as_ptr(), flags, options.as_ptr().cast()) };
    assert_eq!(r, 0, "mounting {target}: {}", std::io::Error::last_os_error());
}

/// A container of this machine's shell that runs `script`.
fn spec(script: &str, more: &str) -> String {
    let limits = r#""Ulimits":[{"Name":"nofile","Soft":1024,"Hard":1024}]"#;
    format!(r#"{{"Image":"shell","Cmd":["/bin/sh","-c","{script}"],{more}"HostConfig":{{"NetworkMode":"none","Binds":["v:/v"],{limits}}}}}"#)
}

/// This machine's shell and `sleep` with the libraries they load, as a root
/// filesystem.
fn shell() -> Vec<u8> {
    // One at a time: musl's `ldd` looks at the first program alone.
    let ldd = |program: &str| Command::new("ldd").arg(program).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let libraries = ldd("/bin/sh") + &ldd("/bin/sleep");
    let mut files: Vec<&str> = libraries.split_whitespace().filter(|w| w.starts_with('/')).map(|w| w.trim_end_matches(':')).collect();
    files.extend(["/bin/sh", "/bin/sleep"]);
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
        self.ok_with(method, path, body.as_bytes())
    }

    fn ok_with(&self, method: &str, path: &str, body: &[u8]) -> String {
        let (status, answer) = self.request(method, path, body).unwrap();
        assert!((200..300).contains(&status) && !answer.contains("\"error\""), "{method} {path}: {answer}\n{}", self.log());
        answer
    }

    /// `keep` counts its runs in a file of its own and one in the volume `v`.
    fn make_container(&self) {
        self.ok_with("POST", "/images/create?fromSrc=-&repo=shell", &shell());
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

    /// The agent too, before it can clean up: stopped until its daemon is
    /// gone, then killed.
    fn lose_power(mut self) {
        let agent: libc::pid_t = std::fs::read_to_string(Path::new(DATA).join("agent.lock")).unwrap().trim().parse().unwrap();
        // SAFETY: signalling the agent of the daemon this test started, in a
        // pid namespace of its own.
        unsafe { libc::kill(agent, libc::SIGSTOP) };
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        // SAFETY: as above.
        unsafe { libc::kill(agent, libc::SIGKILL) };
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
