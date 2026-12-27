//! The agent's standard error is a pipe that the engine reads. It goes on
//! when the engine that read it is gone, or no longer reads: the standard
//! `eprintln!` ends it there, with every container and before it takes down
//! its network, or holds it up. The real agent, in namespaces of its own with
//! an empty /var/lib/ctrs, and this test as its engine. Needs root.
#![cfg(target_os = "linux")]

use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ctrs_proto::Msg;

const WAIT: Duration = Duration::from_secs(20);
/// Set in the copy of this test that runs in the namespaces.
const INSIDE: &str = "CTRS_TEST_INSIDE";

#[test]
fn the_agent_goes_on_when_nobody_reads_its_log() {
    if std::env::var_os(INSIDE).is_some() {
        for reader in [Reader::Reads, Reader::Gone, Reader::Stuck] {
            serve(reader);
        }
        return;
    }
    // SAFETY: a plain getter.
    if unsafe { libc::geteuid() } != 0 {
        assert!(std::env::var_os("CI").is_none(), "needs root for namespaces");
        eprintln!("skipped: needs root for namespaces");
        return;
    }
    let status = Command::new("unshare")
        .args(["-m", "-n", "-p", "-f", "--mount-proc"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "the_agent_goes_on_when_nobody_reads_its_log", "--nocapture"])
        .env(INSIDE, "1")
        .status()
        .unwrap();
    assert!(status.success(), "in the namespaces: {status}");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Reader {
    Reads,
    Gone,
    Stuck,
}

/// One life of an agent, which has a line to write before it answers: it
/// can't turn forwarding on here.
fn serve(reader: Reader) {
    std::fs::create_dir_all("/var/lib/ctrs").unwrap();
    mount("none", "/", "", libc::MS_REC | libc::MS_PRIVATE);
    for dir in ["/var/lib/ctrs", "/run"] {
        mount("tmpfs", dir, "tmpfs", 0);
    }
    if !std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        // SAFETY: a valid NUL-terminated path.
        unsafe { libc::umount2(c"/sys/fs/cgroup".as_ptr(), libc::MNT_DETACH) };
        mount("cgroup2", "/sys/fs/cgroup", "cgroup2", 0);
    }
    let knob = "/proc/sys/net/ipv4/ip_forward";
    mount(knob, knob, "", libc::MS_BIND);
    mount("none", knob, "", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY);
    let engine = UnixListener::bind(format!("/run/h{}.sock", ctrs_proto::HOST_PORT)).unwrap();
    engine.set_nonblocking(true).unwrap();
    let (mut log, stderr) = io::pipe().unwrap();
    if reader == Reader::Stuck {
        fill(&stderr);
    }
    let mut agent = Command::new(env!("CARGO_BIN_EXE_ctrs-init"))
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("CTRS_AGENT_DIR", "/run")
        .stdout(Stdio::null())
        .stderr(OwnedFd::from(stderr))
        .spawn()
        .unwrap();
    let mut log = match reader {
        Reader::Gone => {
            drop(log);
            None
        }
        _ => Some(move || {
            let mut text = String::new();
            log.read_to_string(&mut text).unwrap();
            text
        }),
    };
    let deadline = Instant::now() + WAIT;
    let mut conn = loop {
        match engine.accept() {
            Ok((conn, _)) => break conn,
            Err(_) => assert!(Instant::now() < deadline && agent.try_wait().unwrap().is_none(), "{reader:?}: the agent did not dial"),
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    let mut ping = Vec::new();
    Msg::Ping(7).encode(&mut ping);
    // An agent that has ended refuses it, and the read says so below.
    let _ = conn.write_all(&ping);
    let answered = loop {
        match read_frame(&mut conn) {
            Ok(frame) => match ctrs_proto::decode(&frame).unwrap() {
                Msg::Pong(7) => break Ok(()),
                _ => continue,
            },
            Err(e) => break Err(e),
        }
    };
    drop(conn);
    if answered.is_err() {
        let _ = agent.kill();
    }
    let status = agent.wait().unwrap();
    assert!(answered.is_ok() && status.success(), "{reader:?}: {answered:?}, the agent ended with {status}");
    if reader == Reader::Reads {
        let text = log.as_mut().unwrap()();
        assert!(text.contains("ctrs-init: the containers' way out"), "nothing was written, so nothing was tested: {text:?}");
    }
}

/// Fills a pipe, which blocks its next writer.
fn fill(mut pipe: &io::PipeWriter) {
    let nonblocking = |on: libc::c_int| {
        // SAFETY: sets the flags of a descriptor this test owns.
        assert_eq!(unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, on) }, 0);
    };
    nonblocking(libc::O_NONBLOCK);
    while pipe.write(&[b'x'; 4096]).is_ok() {}
    nonblocking(0);
}

fn read_frame(conn: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut frame = vec![0; 4];
    conn.read_exact(&mut frame)?;
    frame.resize(ctrs_proto::frame_len(frame[..4].try_into().unwrap()).unwrap(), 0);
    conn.read_exact(&mut frame[4..])?;
    Ok(frame)
}

fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong) {
    let c = |s: &str| CString::new(s).unwrap();
    let (source, at, kind) = (c(source), c(target), c(kind));
    // SAFETY: valid NUL-terminated strings, and no data.
    let r = unsafe { libc::mount(source.as_ptr(), at.as_ptr(), kind.as_ptr(), flags, std::ptr::null()) };
    assert_eq!(r, 0, "mounting {target}: {}", io::Error::last_os_error());
}
