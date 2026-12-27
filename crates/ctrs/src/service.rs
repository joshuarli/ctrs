//! `ctrs engine start|stop|status|restart`: bring the engine up detached, or
//! stop it, without any window or service manager.
//!
//! `ctrs engine start` spawns `ctrs daemon` in its own process group with
//! stdio detached and waits for the socket to answer the API — not for a
//! pidfile to appear. `ctrs engine stop` asks the engine itself to shut down
//! (POST /ctrs/shutdown over the instance's own socket, the same teardown as
//! SIGTERM); the pidfile is only a fallback for a wedged socket, and it is
//! signalled only when the recorded process is verified against the OS
//! (alive, and started when the pidfile says it did).
//! A stale pidfile is reported stale, never signalled, and cleaned up by
//! `stop`. The pidfile is named for the socket (`<socket>.pid`), so engines
//! in one directory never share lifecycle metadata.
//!
//! An engine that stops takes its socket away first and then gives its
//! containers their stop timeouts, which can take minutes. The pidfile says
//! `stopping` for as long: `start` waits for its end, `stop` too, and
//! `status` says so.
//!
//! Nothing here creates a docker context; the socket is the contract.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: ctrs engine start | ctrs engine stop | ctrs engine status [--json] | ctrs engine restart\n       ctrs engine check-disk | ctrs engine repair-disk\n       (`ctrs start|stop|restart CONTAINER` drive containers, as docker does)";

/// Longer than the daemon's own shutdown: up to 120 s for its containers'
/// stop timeouts, 2 s after their SIGKILL, then 10 s for the VM.
const SHUTDOWN_SECS: u64 = 150;

fn socket() -> io::Result<PathBuf> {
    super::config::socket()
}

fn pidfile() -> Option<PathBuf> {
    socket().ok().map(|s| super::config::pidfile(&s))
}

/// `(pid, start-time-in-unix-seconds)` from the pidfile.
fn read_pid(path: &std::path::Path) -> Option<(u32, u64)> {
    read_pidfile(path).map(|(pid, started, _)| (pid, started))
}

/// The same, and whether the engine wrote there that it is stopping.
fn read_pidfile(path: &std::path::Path) -> Option<(u32, u64, bool)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let started = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    Some((pid, started, parts.next() == Some("stopping")))
}

/// The engine that no longer answers because it is stopping its containers.
fn stopping() -> Option<u32> {
    let (pid, started, stopping) = read_pidfile(&pidfile()?)?;
    (stopping && pidfile_identity(pid, started)).then_some(pid)
}

fn did_not_exit(pid: u32) -> io::Error {
    io::Error::other(format!("the engine (pid {pid}) did not exit within {SHUTDOWN_SECS}s of being asked to stop"))
}

/// Where the engine logs, for a person to look.
fn daemon_log() -> String {
    let log = super::diag::logs_dir().unwrap_or_default().join("daemon.log");
    super::diag::redact::Redactor::home_only().apply(&log.display().to_string())
}

/// `kill(pid, 0)`: alive (or EPERM, which means alive and not ours — treat as alive),
/// unless it is a zombie: a daemon that has exited is stopped whether or not its
/// parent has reaped it, as a PID 1 that never reaps leaves it.
fn alive(pid: u32) -> bool {
    // SAFETY: no target of the signal; only the existence check.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    (rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)) && !zombie(pid)
}

fn zombie(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z'))).unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        // proc_pidinfo answers ESRCH for a zombie; sysctl does not. libc does
        // not bind XNU's `struct kinfo_proc` (sys/sysctl.h): 648 bytes, opening
        // with `struct extern_proc`, whose `char p_stat` is at byte 36.
        const KINFO_PROC_SIZE: usize = 648;
        const P_STAT_OFFSET: usize = 36;
        let mut buf = [0u64; KINFO_PROC_SIZE / 8];
        let mut len = KINFO_PROC_SIZE;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid as libc::c_int];
        // SAFETY: mib names four levels; buf is a writable buffer of `len` bytes.
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 4, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        let p_stat = buf[P_STAT_OFFSET / 8].to_ne_bytes()[P_STAT_OFFSET % 8];
        rc == 0 && len == KINFO_PROC_SIZE && u32::from(p_stat) == libc::SZOMB
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        false
    }
}

/// This process's start time in unix seconds, from the OS. Used only to
/// recognise a recycled pid; fails closed when the OS will not say.
fn process_start_secs(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = stat.rsplit_once(") ")?.1;
        let field = |n: usize| after.split_whitespace().nth(n);
        let starttime: u64 = field(19)?.parse().ok()?;
        let btime = std::fs::read_to_string("/proc/stat")
            .ok()?
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .find(|w| w[0] == "btime")?[1]
            .parse::<u64>()
            .ok()?;
        // clk_tck is 100 on Linux; do not assume more than the file says.
        Some(btime + starttime / 100)
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: info is a valid out buffer of `size` for this pid.
        let written = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size) };
        (written == (std::mem::size_of::<libc::proc_bsdinfo>() as i32)).then_some(info.pbi_start_tvsec as u64)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// The pidfile's contents name a live process started within two seconds of
/// the recorded start, or nothing may be signalled.
fn pidfile_identity(pid: u32, started: u64) -> bool {
    alive(pid) && process_start_secs(pid).is_some_and(|s| s.abs_diff(started) <= 2)
}

/// What the socket answers, when it answers at all: the engine's pid.
fn socket_pid() -> Option<u32> {
    let r = super::client::request("GET", "/version", None).ok().filter(|r| r.ok())?;
    r.json()["EnginePid"].as_u64().map(|p| p as u32)
}

fn engine_running() -> Option<(u32, u64)> {
    let sock = socket().ok()?;
    if let Some(pid) = socket_pid() {
        // The socket itself identifies the engine; the pidfile only adds
        // the start time for the signal fallback.
        let started = pidfile().and_then(|p| read_pid(&p)).filter(|(p, _)| *p == pid).map(|(_, s)| s).unwrap_or(0);
        return Some((pid, started));
    }
    // Socket dead: only a pidfile that names a live, start-time-matching
    // process counts as running.
    let path = super::config::pidfile(&sock);
    let (pid, started) = read_pid(&path)?;
    pidfile_identity(pid, started).then_some((pid, started))
}

fn stop_pid(pid: u32) -> io::Result<()> {
    // SAFETY: SIGTERM to this pid only; it is ours by the caller's check.
    let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_gone(pid: u32, secs: u64) -> bool {
    for _ in 0..secs * 10 {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Nobody answers, or already the next engine does, which only another pid
/// than that of a known `engine` tells.
fn wait_socket_dead(engine: Option<u32>, secs: u64) -> bool {
    for _ in 0..secs * 10 {
        match socket_pid() {
            Some(pid) if engine.is_none_or(|e| e == pid) => {}
            _ => return true,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn status_json(args: &[String]) -> io::Result<bool> {
    let json = args.iter().any(|a| a == cli_long_json!());
    let unexpected: Vec<&String> = args.iter().filter(|a| a.as_str() != cli_long_json!()).collect();
    if !unexpected.is_empty() {
        return Err(io::Error::other(format!("ctrs engine status: unexpected arguments: {}", unexpected.iter().map(|a| a.as_str()).collect::<Vec<_>>().join(" "))));
    }
    Ok(json)
}

fn status(args: &[String]) -> io::Result<()> {
    let json = status_json(args)?;
    if let Some(pid) = stopping() {
        if json {
            println!("{}", serde_json::json!({"running": false, "stopping": true, "pid": pid}));
        } else {
            println!("ctrs: stopping (pid {pid})");
        }
        std::process::exit(1);
    }
    match engine_running() {
        Some((pid, started)) => {
            let rss_kb = Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().ok()
                .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok());
            let uptime = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)).saturating_sub(started);
            let warnings = engine_warnings();
            let left = super::client::request("GET", "/ctrs/left-behind-volumes", None).ok().filter(|r| r.ok()).map(|r| r.json());
            if json {
                let mut v = serde_json::json!({"running": true, "pid": pid, "rss_kb": rss_kb.unwrap_or(0), "socket": super::config::socket()?.display().to_string(), "warnings": warnings, "left_behind_volumes": left});
                if started != 0 {
                    v["uptime_secs"] = serde_json::json!(uptime);
                }
                println!("{v}");
            } else {
                let rss = rss_kb.map(|k| format!("{} MB", k / 1024)).unwrap_or_else(|| "?".to_owned());
                let up = if started != 0 { format!(", uptime {uptime}s") } else { String::new() };
                println!("ctrs: running (pid {pid}{up}, rss {rss}, socket {})", super::config::socket()?.display());
                for warning in &warnings {
                    println!("ctrs: warning: {warning}");
                }
                for line in left.iter().flat_map(left_behind_lines) {
                    println!("ctrs: {line}");
                }
            }
            Ok(())
        }
        None => {
            if json {
                println!("{{\"running\":false}}");
            } else {
                println!("ctrs: not running");
            }
            std::process::exit(1);
        }
    }
}

/// `GET /ctrs/left-behind-volumes` in words, the largest first.
fn left_behind_lines(left: &serde_json::Value) -> Vec<String> {
    const SHOWN: usize = 10;
    let mut volumes: Vec<(&str, Option<u64>)> = left["volumes"].as_array().into_iter().flatten().map(|v| (v["name"].as_str().unwrap_or_default(), v["size"].as_u64())).collect();
    volumes.sort_by_key(|(_, size)| std::cmp::Reverse(size.unwrap_or(u64::MAX)));
    let mut lines: Vec<String> = volumes
        .iter()
        .take(SHOWN)
        .map(|(name, size)| {
            match size {
                Some(b) => format!("warning: volume data left behind: {name} ({})", super::docker_client::format::human_size_precision(*b as f64, 3)),
                None => format!("warning: volume data may be left behind: {name} (unknown until `docker system df` measures it)"),
            }
        })
        .collect();
    if volumes.len() > SHOWN {
        lines.push(format!("warning: volume data left behind: {} more (all with --json)", volumes.len() - SHOWN));
    }
    if left["measured"] == false {
        lines.push("volume data left behind by earlier runs: unknown until `docker system df` measures it".to_owned());
    }
    lines
}

/// The engine's `/info` warnings, such as a data disk that needs repair;
/// none when it does not answer.
fn engine_warnings() -> Vec<String> {
    let Some(info) = super::client::request("GET", "/info", None).ok().filter(|r| r.ok()) else { return Vec::new() };
    info.json()["Warnings"].as_array().map(|w| w.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()).unwrap_or_default()
}

/// Checks or repairs the data disk, which only a stopped engine leaves alone.
fn data_disk(run: fn() -> io::Result<()>) -> io::Result<()> {
    if let Some(pid) = stopping() {
        return Err(io::Error::other(format!("the engine is still stopping (pid {pid}): try again when it has ended")));
    }
    if let Some((pid, _)) = engine_running() {
        return Err(io::Error::other(format!("the engine is running (pid {pid}): stop it with `ctrs engine stop` first")));
    }
    run()
}

fn start() -> io::Result<()> {
    if let Some(pid) = stopping() {
        eprintln!("ctrs: waiting for the engine that is stopping (pid {pid})");
        if !wait_gone(pid, SHUTDOWN_SECS) {
            return Err(did_not_exit(pid));
        }
    }
    if let Some((pid, _)) = engine_running() {
        println!("ctrs: already running (pid {pid})");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let mut child = Command::new(&exe)
        .arg(cli_daemon!())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        // The socket answers only once the engine is booted; the pidfile
        // does not exist before then, so readiness means readiness.
        if let Some(pid) = socket_pid() {
            println!("ctrs: running (pid {pid})");
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            // Lost the race to a sibling start: once the socket answers, it
            // is with that engine's identity, so this one succeeded too.
            let sibling = Instant::now() + Duration::from_millis(500);
            while socket_pid().is_none() && (Instant::now() < sibling || (listening() && Instant::now() < deadline)) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Some(pid) = socket_pid() {
                println!("ctrs: running (pid {pid})");
                return Ok(());
            }
            return Err(io::Error::other(format!("the daemon exited during startup ({status}); see {}", daemon_log())));
        }
        if Instant::now() > deadline {
            return Err(io::Error::other(format!("the socket did not answer within 10s (see {})", daemon_log())));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An engine has the socket, though it may not answer before it has booted.
fn listening() -> bool {
    socket().is_ok_and(|s| std::os::unix::net::UnixStream::connect(s).is_ok())
}

fn stop() -> io::Result<()> {
    // Another `ctrs engine stop` was first, or the service manager.
    if let Some(pid) = stopping() {
        if !wait_gone(pid, SHUTDOWN_SECS) {
            return Err(did_not_exit(pid));
        }
        println!("ctrs: stopped");
        return Ok(());
    }
    // The engine itself: the same teardown as SIGTERM, asked for over the
    // socket rather than signalled at a pid.
    let engine_pid = engine_running().map(|(pid, _)| pid);
    if let Ok(r) = super::client::request("POST", "/ctrs/shutdown", None)
        && r.ok()
    {
        if !wait_socket_dead(engine_pid, 10) {
            return Err(io::Error::other("the engine did not exit within 10s of being asked to stop"));
        }
        // The daemon removes its socket first, then stops its containers and
        // the VM while it still holds the data root.
        if let Some(pid) = engine_pid.or_else(stopping)
            && !wait_gone(pid, SHUTDOWN_SECS)
        {
            return Err(did_not_exit(pid));
        }
        println!("ctrs: stopped");
        return Ok(());
    }
    // Fallback: a wedged socket or a daemon that never came up. The pidfile
    // gets signalled only when its process is verified against the OS.
    match pidfile().and_then(|path| read_pid(&path).map(|p| (p, path))) {
        Some(((pid, started), path)) => {
            if pidfile_identity(pid, started) {
                stop_pid(pid)?;
                if wait_gone(pid, 10) {
                    let _ = std::fs::remove_file(&path);
                    println!("ctrs: stopped");
                    Ok(())
                } else {
                    Err(io::Error::other("the daemon did not exit within 10s"))
                }
            } else {
                if alive(pid) {
                    Err(io::Error::other(format!("pid {pid} does not look like this engine's daemon; refusing to signal it (verify {} and the process)", daemon_log())))
                } else {
                    let _ = std::fs::remove_file(&path);
                    println!("ctrs: not running (removed stale pidfile)");
                    Ok(())
                }
            }
        }
        None => {
            println!("ctrs: not running");
            Ok(())
        }
    }
}

fn validate(args: &[String]) -> io::Result<()> {
    match args.first().map(String::as_str) {
        Some(cli_start!() | cli_stop!() | cli_restart!() | cli_check_disk!() | cli_repair_disk!()) if args.len() == 1 => Ok(()),
        Some(cli_start!() | cli_stop!() | cli_restart!() | cli_check_disk!() | cli_repair_disk!()) => Err(io::Error::other(format!("ctrs engine: unexpected arguments: {}", args[1..].join(" ")))),
        Some(cli_status!()) => status_json(&args[1..]).map(drop),
        _ => Err(io::Error::other(USAGE)),
    }
}

#[cfg(test)]
pub(crate) fn validate_args(args: &[String]) -> io::Result<()> { validate(args) }

pub fn run(args: &[String]) -> io::Result<()> {
    validate(args)?;
    match args[0].as_str() {
        cli_start!() => start(),
        cli_stop!() => stop(),
        cli_status!() => status(&args[1..]),
        cli_restart!() => { stop()?; start() }
        cli_check_disk!() => data_disk(super::disk_check::check),
        cli_repair_disk!() => data_disk(super::disk_check::repair),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use crate::config::pidfile;

    #[test]
    fn the_pidfile_is_named_for_the_socket() {
        assert_eq!(pidfile(std::path::Path::new("/tmp/a.sock")), std::path::Path::new("/tmp/a.sock.pid"));
        assert_eq!(pidfile(std::path::Path::new("/tmp/a.sock")), pidfile(std::path::Path::new("/tmp/a.sock")));
        assert_ne!(pidfile(std::path::Path::new("/tmp/a.sock")), pidfile(std::path::Path::new("/tmp/b.sock")));
    }

    /// A service manager that sends SIGKILL before the daemon's shutdown is
    /// over kills the containers still inside their stop timeouts, so each
    /// example waits as long as `ctrs engine stop` does.
    #[test]
    fn the_service_examples_wait_as_long_as_engine_stop() {
        let read = |path: &str| std::fs::read_to_string(format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let secs = super::SHUTDOWN_SECS;
        let openrc = read("examples/openrc/ctrs");
        assert!(openrc.contains(&format!(": \"${{retry:=TERM/{secs}/KILL/5}}\"")), "the OpenRC service's retry");
        assert_eq!(openrc.matches("retry").count(), 1, "one retry, which /etc/conf.d/ctrs can set");
        let units = read("docs/launchd.md");
        assert!(units.contains(&format!("<key>ExitTimeOut</key><integer>{secs}</integer>")), "the launchd agent's ExitTimeOut");
        assert!(units.contains(&format!("\nTimeoutStopSec={secs}\n")), "the systemd unit's TimeoutStopSec");
    }

    #[test]
    fn an_exited_daemon_nobody_reaped_is_gone() {
        let mut child = std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
        let gone = super::wait_gone(child.id(), 5);
        child.wait().unwrap();
        assert!(gone, "a zombie counted as alive");
    }
}
