//! The BuildKit builder ctrs provisions for `docker build`: a docker-container
//! builder on ctrs's engine, made on first use and reused after. Plain
//! `docker build` goes through it through buildx (see buildwith.rs).
//!
//! buildx is the plugin the Docker CLI would find (`cliPluginsExtraDirs`,
//! the configuration's `cli-plugins`, the system directories), run on its
//! own as Compose runs it: no docker executable is involved.

use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::docker_client::plugins;

/// ctrs's BuildKit builder, a docker-container one on the engine's endpoint.
pub const BUILDER: &str = "ctrs-build";

/// Makes the builder if it is not there (called by `ctrs build-with ctrs`, cheap when it is).
pub fn ensure_builder() {
    let _ = builder();
}

pub fn builder() -> io::Result<bool> {
    let config = plugins::Config::from_env()?;
    let buildx = match plugins::get(&config, "buildx", plugins::Builtins::Conflict) {
        Some(p) if p.error.is_none() => p,
        found => {
            let why = found.and_then(|p| p.error.map(|e| format!(" ({e})"))).unwrap_or_default();
            println!("docker build: no buildx plugin here{why}, so ctrs's builder `{BUILDER}` is not made");
            return Ok(false);
        }
    };
    // buildx talks to the daemon, and can wait on it for good: give the
    // daemon (just started) a few seconds, else skip.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !crate::client::alive() {
        if std::time::Instant::now() > deadline {
            return Err(io::Error::other("the ctrs daemon isn't answering yet"));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let inspect = standalone(&buildx.path, &["inspect", BUILDER], Stdio::piped())?;
    let mut exists = inspect.status.success();
    // Without default-load a docker-container builder keeps what it builds
    // to itself: `docker build -t x .` builds and `docker run x` finds
    // nothing. One made without it is made again; --keep-state keeps its
    // cache volume, which the daemon's builder container reuses.
    if exists && !String::from_utf8_lossy(&inspect.stdout).contains("default-load") {
        exists = !standalone(&buildx.path, &["rm", "--keep-state", BUILDER], Stdio::null())?.status.success();
    }
    if !exists {
        // The endpoint, not a docker context: ctrs never creates one.
        let endpoint = format!("unix://{}", crate::client::socket()?.display());
        let made = standalone(&buildx.path, &["create", "--name", BUILDER, "--driver", "docker-container", "--driver-opt", "default-load=true", &endpoint], Stdio::null())?;
        if !made.status.success() {
            return Err(io::Error::other(failure("buildx create failed", &made.stderr)));
        }
    }
    // Which builder plain `docker build` uses, Docker's or ctrs's, as
    // chosen (crate::buildwith): it needs this builder to exist.
    if let Err(e) = crate::buildwith::apply() {
        println!("docker build: could not set which builder it uses ({e})");
    }
    Ok(true)
}

/// buildx run standalone: without the variable that tells a plugin a CLI
/// started it, its commands are its own top-level ones.
fn standalone(buildx: &Path, args: &[&str], stdout: Stdio) -> io::Result<Output> {
    Command::new(buildx).args(args).env_remove("DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND").stdin(Stdio::null()).stdout(stdout).stderr(Stdio::piped()).output()
}

/// What failed, with the tool's own last error line when it gave one.
fn failure(what: &str, stderr: &[u8]) -> String {
    let err = String::from_utf8_lossy(stderr);
    match err.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(line) => format!("{what}: {}", line.trim_start_matches("ERROR: ")),
        None => what.to_owned(),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_carries_the_tools_last_error_line() {
        assert_eq!(failure("buildx create failed", b""), "buildx create failed");
        assert_eq!(
            failure("buildx create failed", b"Warning: x\nERROR: failed to initialize builder ctrs-build (ctrs-build0): permission denied\n\n"),
            "buildx create failed: failed to initialize builder ctrs-build (ctrs-build0): permission denied"
        );
    }
}
