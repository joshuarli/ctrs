//! A Linux container build cannot read the checkout's Git directory (a
//! worktree's `.git` names a path outside the mount), so it passes the
//! revision in `CTRS_GIT_COMMIT`.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CTRS_GIT_COMMIT");
    let commit = match std::env::var("CTRS_GIT_COMMIT") {
        Ok(given) => given,
        Err(_) => {
            let mut watched = vec!["HEAD".to_owned(), "logs/HEAD".to_owned(), "packed-refs".to_owned()];
            watched.extend(git(&["symbolic-ref", "-q", "HEAD"]));
            for name in watched {
                if let Some(path) = git(&["rev-parse", "--git-path", &name]).map(PathBuf::from)
                    && path.exists()
                {
                    println!("cargo:rerun-if-changed={}", path.display());
                }
            }
            git(&["rev-parse", "--short", "HEAD"]).unwrap_or_default()
        }
    };
    println!("cargo:rustc-env=CTRS_GIT_COMMIT={commit}");
}
