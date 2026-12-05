#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Ctrl-C while e2fsck works on the clone reaches the terminal's whole
/// process group: `ctrs` removes the clone and dies by the signal, and the
/// image stays as it was.
#[test]
fn an_interrupted_check_removes_its_clone_and_dies_by_the_signal() {
    for (command, clone) in [("check-disk", "data.img.check"), ("repair-disk", "data.img.repair")] {
        let dir = std::env::temp_dir().join(format!("ctrs-{command}-interrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data/vm")).unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let image = dir.join("data/vm/data.img");
        let disk: Vec<u8> = (0..8192u32).map(|i| i as u8).collect();
        std::fs::write(&image, &disk).unwrap();
        let started = dir.join("e2fsck-started");
        let e2fsck = dir.join("bin/e2fsck");
        std::fs::write(&e2fsck, format!("#!/bin/sh\n: > '{}'\nexec sleep 60\n", started.display())).unwrap();
        std::fs::set_permissions(&e2fsck, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_ctrs"))
            .args(["engine", command])
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", dir.join("bin").display()))
            .env("HOME", &dir)
            .env("CTRS_DATA_DIR", dir.join("data"))
            .env("CTRS_STATE_DIR", dir.join("state"))
            .env("CTRS_SOCKET", dir.join("docker.sock"))
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert!(child.try_wait().unwrap().is_none(), "{command} ended before e2fsck started");
            assert!(Instant::now() < deadline, "{command} never started e2fsck");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(image.with_file_name(clone).exists(), "{command} works on a clone");
        let group = i32::try_from(child.id()).unwrap();
        // SAFETY: killpg only sends a signal to the process group this test started.
        assert_eq!(unsafe { libc::killpg(group, libc::SIGINT) }, 0);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGINT), "{command}: stderr {}", String::from_utf8_lossy(&out.stderr));
        let mut left: Vec<String> = std::fs::read_dir(dir.join("data/vm")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["data.img"], "{command}");
        assert_eq!(std::fs::read(&image).unwrap(), disk, "{command}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
