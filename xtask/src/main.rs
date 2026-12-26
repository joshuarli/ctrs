//! Build tasks for ctrs. Run with `cargo xtask <task>`.
//!
//!   guest    build ctrs-init for the guest and pack guest/out/initramfs.cpio
//!   kernel   build the guest kernel into guest/out/Image (needs a Docker engine)
//!   disk     make the empty data disk template guest/out/data.img (needs a Docker engine)
//!   host     build the `ctrs` binary, sign it with the virtualization entitlement,
//!            and link `ctrs-client` to it beside it
//!   linux    `ctrs` and `ctrs-init` for a Linux host, in target/linux/release,
//!            and the `ctrs-client` link beside `ctrs` (built in a Linux
//!            container: needs a Docker engine, ctrs works)
//!   all      guest + host
//!
//! guest, kernel, disk and host are for Apple silicon Macs, the only macOS
//! host ctrs supports. `linux --arch amd64|arm64` picks the Linux host
//! build's architecture; it defaults to this machine's.
//!
//! `kernel --page-size 16k` builds the opt-in 16 KiB base-page arm64 kernel,
//! guest/out/Image-16k, beside the default 4 KiB one.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

#[path = "../../guest/disk_capacity.rs"]
mod disk_capacity;

/// Which architecture the Linux host build is for; `--arch` selects it. One
/// flag, one value; aliases map to one canonical value; unknown or
/// conflicting flags are refused before anything runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arch {
    Arm64,
    X86_64,
}

/// `x86_64` (`amd64`, `x86-64`, `intel`) selects x86-64; `arm64` (`aarch64`)
/// selects ARM. The default follows the machine the build runs on.
fn default_arch() -> Arch {
    if cfg!(target_arch = "x86_64") { Arch::X86_64 } else { Arch::Arm64 }
}

fn parse_arch(value: &str) -> Option<Arch> {
    match value {
        "arm64" | "aarch64" => Some(Arch::Arm64),
        "amd64" | "x86_64" | "x86-64" | "intel" => Some(Arch::X86_64),
        _ => None,
    }
}

/// The guest kernel's base page size. 16 KiB is an opt-in arm64 variant;
/// Apple silicon has no 64 KiB granule.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum PageSize {
    #[default]
    K4,
    K16,
}

fn parse_page_size(value: &str) -> Option<PageSize> {
    match value {
        "4k" | "4096" => Some(PageSize::K4),
        "16k" | "16384" => Some(PageSize::K16),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Options {
    arch: Arch,
    page_size: PageSize,
}

/// Parses `--arch` and `--page-size` from the argument slice (everything
/// after the task). One flag, one value; unknown flags, repeated flags, an
/// architecture for any task but `linux` and a page size for any task but
/// `kernel` are errors.
fn parse(task: &str, args: &[String], default: Arch) -> Result<Options, String> {
    let mut arch: Option<Arch> = None;
    let mut page_size: Option<PageSize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--arch" => {
                let value = args.get(i + 1).ok_or("--arch needs a value (arm64, aarch64, amd64, x86_64, x86-64, intel)")?;
                let parsed = parse_arch(value).ok_or_else(|| format!("--arch {value} is not supported (want arm64, aarch64, amd64, x86_64, x86-64 or intel)"))?;
                if arch.is_some() {
                    return Err("--arch given more than once".into());
                }
                if task != "linux" {
                    return Err("--arch applies only to `linux`: the macOS guest and host are for Apple silicon".into());
                }
                arch = Some(parsed);
                i += 2;
            }
            "--page-size" => {
                let value = args.get(i + 1).ok_or("--page-size needs a value (4k, 16k)")?;
                let parsed = parse_page_size(value).ok_or_else(|| format!("--page-size {value} is not supported (want 4k or 16k; Apple silicon has no 64 KiB pages)"))?;
                if page_size.is_some() {
                    return Err("--page-size given more than once".into());
                }
                if task != "kernel" {
                    return Err("--page-size applies only to `kernel`".into());
                }
                page_size = Some(parsed);
                i += 2;
            }
            other => return Err(format!("unknown argument {other:?} (known flags: --arch, --page-size)")),
        }
    }
    Ok(Options { arch: arch.unwrap_or(default), page_size: page_size.unwrap_or_default() })
}

/// The guest's target: the Linux VM on an Apple silicon Mac.
const GUEST_TARGET: &str = "aarch64-unknown-linux-musl";

impl Arch {
    /// Where the Linux binaries land: target/linux/release for arm64,
    /// target/linux-x86_64/release for amd64.
    fn linux_out(self) -> &'static str {
        match self {
            Arch::Arm64 => "linux",
            Arch::X86_64 => "linux-x86_64",
        }
    }

    /// The cargo registry cache for the Linux build (separate per architecture).
    fn linux_cache(self) -> &'static str {
        match self {
            Arch::Arm64 => "ctrs-cargo-aarch64-musl",
            Arch::X86_64 => "ctrs-cargo-amd64",
        }
    }

    /// The cargo git cache: the git dependencies' databases and checkouts.
    fn linux_git_cache(self) -> &'static str {
        match self {
            Arch::Arm64 => "ctrs-cargo-git-aarch64-musl",
            Arch::X86_64 => "ctrs-cargo-git-amd64",
        }
    }
}

/// The AMD64 build container's rustup home: the pinned nightly lives here, so it is
/// installed once per cache instead of on every run.
const LINUX_RUSTUP_CACHE: &str = "ctrs-rustup-amd64";
const LINUX_RUSTUP_HOME: &str = "/ctrs-rustup";

/// Where a Linux build cache lives: the Docker volume `name`, or, when
/// `CTRS_LINUX_CACHE_DIR` names a directory, that directory's `name` entry. A CI
/// runner starts with no volumes, so it sets the variable and persists the
/// directory with its cache action; a developer's volumes persist on their own.
fn cache_source(dir: Option<&Path>, name: &str) -> String {
    match dir {
        Some(dir) => dir.join(name).display().to_string(),
        None => name.to_string(),
    }
}

/// `cache_source` for this process, creating the directory a bind mount needs.
fn cache_mount(name: &str) -> io::Result<String> {
    let dir = match std::env::var_os("CTRS_LINUX_CACHE_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            if !dir.is_absolute() {
                return Err(io::Error::other(format!("CTRS_LINUX_CACHE_DIR must be an absolute path, got {}", dir.display())));
            }
            fs::create_dir_all(dir.join(name))?;
            Some(dir)
        }
        None => None,
    };
    Ok(cache_source(dir.as_deref(), name))
}

/// guest/out, where the kernel, initramfs and disk template land.
fn guest_out(root: &Path) -> io::Result<PathBuf> {
    let out = root.join("guest/out");
    fs::create_dir_all(&out)?;
    Ok(out)
}

fn main() -> ExitCode {
    let task = std::env::args().nth(1).unwrap_or_default();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let args: Vec<String> = std::env::args().skip(2).collect();
    let Options { arch, page_size } = match parse(&task, &args, default_arch()) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("xtask {task}: {e}");
            return ExitCode::from(2);
        }
    };
    let result = match task.as_str() {
        "guest" => guest(&root),
        "kernel" => kernel(&root, page_size),
        "disk" => disk(&root),
        "host" => host(&root),
        "linux" => linux(&root, arch),
        "all" => guest(&root).and_then(|()| host(&root)),
        _ => {
            eprintln!("usage: cargo xtask <guest|kernel|disk|host|linux|all> [linux: --arch arm64|aarch64|amd64|x86_64|x86-64|intel] [kernel: --page-size 4k|16k]");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask {task}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The revision `crates/ctrs/build.rs` embeds, read here because the Linux
/// build container cannot read the checkout's Git directory.
fn source_revision(root: &Path) -> String {
    match Command::new("git").arg("-C").arg(root).args(["rev-parse", "--short", "HEAD"]).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        _ => String::new(),
    }
}

fn run(cmd: &mut Command) -> io::Result<()> {
    let status = cmd.status()?;
    if !status.success() {
        return Err(io::Error::other(format!("{cmd:?} failed: {status}")));
    }
    Ok(())
}

fn guest(root: &Path) -> io::Result<()> {
    run(Command::new(env!("CARGO")).current_dir(root).args(["build", "--release", "-p", "ctrs-init", "--target", GUEST_TARGET]))?;
    let init = fs::read(root.join("target").join(GUEST_TARGET).join("release/ctrs-init"))?;

    // Uncompressed on purpose: it is small, and the kernel skips decompression.
    let mut cpio = Cpio::default();
    for dir in ["dev", "proc", "sys", "run", "tmp", "etc"] {
        cpio.dir(dir);
    }
    // The kernel opens /dev/console for PID 1 before any filesystem is mounted.
    cpio.char_dev("dev/console", 0o600, 5, 1);
    cpio.file("init", 0o755, &init);
    let path = guest_out(root)?.join("initramfs.cpio");
    fs::write(&path, cpio.finish())?;
    println!("{} ({} KiB)", path.display(), fs::metadata(&path)?.len() / 1024);
    Ok(())
}

/// The 4 KiB kernel builds in the cached tree in the `ctrs-kbuild` volume and
/// the 16 KiB one in `ctrs-kbuild-16k`, since each builds in its source tree.
fn kernel(root: &Path, page_size: PageSize) -> io::Result<()> {
    let src = root.join("guest/kernel");
    let out = guest_out(root)?;
    let (kpages, cache) = match page_size {
        PageSize::K4 => ("KPAGES=4k", "ctrs-kbuild:/build"),
        PageSize::K16 => ("KPAGES=16k", "ctrs-kbuild-16k:/build"),
    };
    // The tarball is fetched and verified here, on the host, and mounted read-only: the
    // build container never downloads the source.
    let source = fetch_pinned(root, "linux")?;
    run(Command::new("docker").args(kernel_docker_args(kpages, cache, &src, &source, &out)?))
}

/// An input that `sources.lock.json` pins, as `scripts/fetch-input.xsh` reports it.
#[derive(Debug, PartialEq, Eq)]
struct PinnedInput {
    version: String,
    path: PathBuf,
}

/// Fetches the named input, which refuses bytes that miss the pinned size or
/// SHA-256, and returns its version and path.
fn fetch_pinned(root: &Path, name: &str) -> io::Result<PinnedInput> {
    let output = Command::new("sh")
        .current_dir(root)
        .args(["bootstrap/buildlib-tasks", "scripts/fetch-input.xsh", name])
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!("fetching the pinned input {name} failed: {}", output.status)));
    }
    parse_pinned_input(&String::from_utf8_lossy(&output.stdout))
}

/// Reads the `VERSION PATH` line `scripts/fetch-input.xsh` prints.
fn parse_pinned_input(stdout: &str) -> io::Result<PinnedInput> {
    match stdout.trim_end().split_once(' ') {
        Some((version, path)) if !version.is_empty() && !path.is_empty() && !path.contains('\n') => {
            Ok(PinnedInput { version: version.to_owned(), path: PathBuf::from(path) })
        }
        _ => Err(io::Error::other(format!("scripts/fetch-input.xsh printed {stdout:?}, not \"VERSION PATH\""))),
    }
}

/// The `docker run` arguments of the kernel build: the verified tarball's directory is
/// mounted at /inputs, where `build.sh` expects `linux-$KVER.tar.xz`, and its version is KVER.
fn kernel_docker_args(kpages: &str, cache: &str, src: &Path, source: &PinnedInput, out: &Path) -> io::Result<Vec<String>> {
    let file = source.path.file_name().and_then(|name| name.to_str());
    let dir = source.path.parent().filter(|dir| !dir.as_os_str().is_empty());
    let (Some(file), Some(dir)) = (file, dir) else {
        return Err(io::Error::other(format!("{} is not a file in a directory", source.path.display())));
    };
    if file != format!("linux-{}.tar.xz", source.version) {
        return Err(io::Error::other(format!("{file} is not linux-{}.tar.xz", source.version)));
    }
    Ok([
        "run",
        "--rm",
        "-e",
        kpages,
        "-e",
        &format!("KVER={}", source.version),
        "-v",
        cache,
        "-v",
        &format!("{}:/src:ro", src.display()),
        "-v",
        &format!("{}:/inputs:ro", dir.display()),
        "-v",
        &format!("{}:/out", out.display()),
        "ghcr.io/joshuarli/musl-toolchain@sha256:5f6f992eb3c671fde7f41bdd93b07da10ba96bb5a476d99544ad21d6f0dfe9f7",
        "sh",
        "/src/build.sh",
    ]
    .map(str::to_owned)
    .to_vec())
}

/// A sparse 1 TiB ext4 image with lazily initialised inode tables: it uses a
/// few MB on the Mac until data is written. Each install copies it (an APFS
/// clone, so instant) into its data directory on first boot.
fn disk(root: &Path) -> io::Result<()> {
    let out = guest_out(root)?;
    let script = format!(
        "set -e; apt-get update -qq >/dev/null && apt-get install -y -qq e2fsprogs >/dev/null; \
         rm -f /out/data.img; truncate -s {} /out/data.img; \
         mkfs.ext4 -q -F -m 0 -L ctrs-data -E lazy_itable_init=1,lazy_journal_init=1 /out/data.img", disk_capacity::MINIMUM_BYTES);
    run(Command::new("docker").args([
        "run",
        "--rm",
        "-v",
        &format!("{}:/out", out.display()),
        "debian:trixie@sha256:9c6e381421d0f48d1b8133e573f33c185ee16cbf505eda9c4a8a4791b25ea8a6",
        "sh",
        "-c",
        &script,
    ]))?;
    let meta = fs::metadata(out.join("data.img"))?;
    println!("{} ({} GiB sparse)", out.join("data.img").display(), meta.len() >> 30);
    Ok(())
}

fn host(root: &Path) -> io::Result<()> {
    run(Command::new(env!("CARGO")).current_dir(root).args(["build", "--release", "-p", "ctrs"]))?;
    let bin = root.join("target/release/ctrs");
    if cfg!(target_os = "macos") {
        // Virtualization.framework refuses to start a VM without this entitlement.
        run(Command::new("codesign").args(["--force", "--sign", "-", "--entitlements"])
            .arg(root.join("crates/ctrs/ctrs.entitlements"))
            .arg(&bin))?;
    }
    let link = link_client_entrypoint(&bin)?;
    println!("{} ({} KiB)", bin.display(), fs::metadata(&bin)?.len() / 1024);
    println!("{} -> {}", link.display(), fs::read_link(&link)?.display());
    Ok(())
}

/// Makes `ctrs-client` beside `bin` a symlink to it by its file name,
/// replacing whatever was there in one rename.
fn link_client_entrypoint(bin: &Path) -> io::Result<PathBuf> {
    let name = bin.file_name().ok_or_else(|| io::Error::other(format!("{} names no file", bin.display())))?;
    let link = bin.with_file_name("ctrs-client");
    let staged = bin.with_file_name(".ctrs-client.new");
    match fs::remove_file(&staged) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::os::unix::fs::symlink(name, &staged)?;
    if let Err(e) = fs::rename(&staged, &link) {
        let _ = fs::remove_file(&staged);
        return Err(io::Error::new(e.kind(), format!("{}: {e}", link.display())));
    }
    Ok(link)
}

/// The Linux host build, native, in a container: amd64 runs the rust image
/// natively (x86_64 under it compiles straight for x86_64); arm64 runs a
/// pinned cross toolchain on the *build* platform — the compiler and build
/// scripts run natively there, targeting aarch64 musl, never a target
/// emulator for compilation. The cargo registry and git caches, and the AMD64
/// build's rustup home, are cached per architecture (see `cache_source`).
fn linux(root: &Path, arch: Arch) -> io::Result<()> {
    linux_build(root, arch)
}

fn linux_build(root: &Path, arch: Arch) -> io::Result<()> {
    let out = arch.linux_out();
    let cache = cache_mount(arch.linux_cache())?;
    let git_cache = cache_mount(arch.linux_git_cache())?;
    let commit = format!("CTRS_GIT_COMMIT={}", source_revision(root));
    /// The platform the Linux builds run on: the host's own architecture.
    /// The arm64 cross path runs the matching variant of the pinned
    /// toolchain, natively, wherever it runs.
    #[cfg(target_arch = "aarch64")]
    const BUILDPLATFORM: &str = "linux/arm64";
    #[cfg(not(target_arch = "aarch64"))]
    const BUILDPLATFORM: &str = "linux/amd64";

    // The build container runs as root: on a Linux host, a release directory
    // it creates is root's, and the host could not add the ctrs-client link.
    fs::create_dir_all(root.join("target").join(out).join("release"))?;
    match arch {
        Arch::Arm64 => {
            // Pinned: messense/rust-musl-cross (rustc 1.96.1, gcc 12.4.0,
            // aarch64 musl 1.2.x), built from the Debian toolchain by that
            // project. Build-only; never redistributed.
            run(Command::new("docker")
                .args(["run", "--rm", "--platform", BUILDPLATFORM, "-v"])
                .arg(format!("{}:/src", root.display()))
                .args([
                    "-v",
                    &format!("{cache}:/root/.cargo/registry"),
                    "-v",
                    &format!("{git_cache}:/root/.cargo/git"),
                    "-w",
                    "/src",
                    "-e",
                    &format!("CARGO_TARGET_DIR=/src/target/{out}"),
                    // messense ships aarch64-unknown-linux-musl-gcc; the repo's
                    // guest config wants rust-lld, which cannot drive crt paths
                    // for the full release build.
                    "-e",
                    &commit,
                    "-e",
                    "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-unknown-linux-musl-gcc",
                    // The user's global config injects a mold -B path; override it.
                    "-e",
                    "CARGO_ENCODED_RUSTFLAGS=",
                    // The repo's rust-toolchain.toml requests nightly-2026-11-09,
                    // which this image does not ship and whose musl std rustup has
                    // not been installed for; the image's stable carries the target.
                    "-e",
                    "RUSTUP_TOOLCHAIN=stable",
                    "messense/rust-musl-cross:aarch64-musl@sha256:02e790506c5f15a533bc05b3af8719b16a8a2314480f6f0fdc0166432035d9b4",
                    "sh",
                    "-c",
                    // The container runs as root and owns target/linux; the copy
                    // keeps the published layout at target/linux/release.
                    "set -e; cargo build --release --target aarch64-unknown-linux-musl -p ctrs -p ctrs-init \
                        && mkdir -p /src/target/linux/release \
                        && cp /src/target/linux/aarch64-unknown-linux-musl/release/ctrs /src/target/linux/aarch64-unknown-linux-musl/release/ctrs-init /src/target/linux/release/",
                ]))?;
        }
        Arch::X86_64 => {
            let rustup_cache = cache_mount(LINUX_RUSTUP_CACHE)?;
            run(Command::new("docker")
                .args(["run", "--rm", "--platform", "linux/amd64", "-v"])
                .arg(format!("{}:/src", root.display()))
                .args([
                    "-v",
                    &format!("{cache}:/usr/local/cargo/registry"),
                    "-v",
                    &format!("{git_cache}:/usr/local/cargo/git"),
                    "-v",
                    &format!("{rustup_cache}:{LINUX_RUSTUP_HOME}"),
                    "-w",
                    "/src",
                    "-e",
                    &format!("CARGO_TARGET_DIR=/src/target/{out}"),
                    // The repo's cross-linking setting is for the guest build from macOS.
                    "-e",
                    &commit,
                    "-e",
                    "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=cc",
                    // The user's global config injects a mold -B path; override it.
                    "-e",
                    "CARGO_ENCODED_RUSTFLAGS=",
                    "-e",
                    &format!("RUSTUP_HOME={LINUX_RUSTUP_HOME}"),
                    "rust:1.100.0-alpine@sha256:de1e0058543a81ed7b046629167db587c67a94bdf37cce14eb27f0ec83baaffb",
                    "sh",
                    "-c",
                    // The cached rustup home starts empty: the image's own home sets the
                    // minimal profile, which the pinned nightly's install must keep.
                    "set -e; rustup set profile minimal; apk add -q musl-dev && cargo build --release -p ctrs -p ctrs-init",
                ]))?;
        }
    }
    let release = root.join("target").join(out).join("release");
    for b in ["ctrs", "ctrs-init"] {
        let p = release.join(b);
        println!("{} ({} KiB)", p.display(), fs::metadata(&p)?.len() / 1024);
    }
    let link = link_client_entrypoint(&release.join("ctrs"))?;
    println!("{} -> {}", link.display(), fs::read_link(&link)?.display());
    Ok(())
}



/// Minimal writer for the "newc" cpio format the kernel unpacks as initramfs.
#[derive(Default)]
struct Cpio {
    buf: Vec<u8>,
    ino: u32,
}

impl Cpio {
    fn dir(&mut self, name: &str) {
        self.entry(name, 0o040_755, 2, (0, 0), &[]);
    }

    fn char_dev(&mut self, name: &str, perm: u32, major: u32, minor: u32) {
        self.entry(name, 0o020_000 | perm, 1, (major, minor), &[]);
    }

    fn file(&mut self, name: &str, perm: u32, data: &[u8]) {
        self.entry(name, 0o100_000 | perm, 1, (0, 0), data);
    }

    fn entry(&mut self, name: &str, mode: u32, nlink: u32, rdev: (u32, u32), data: &[u8]) {
        self.ino += 1;
        let fields = [
            self.ino,
            mode,
            0, // uid
            0, // gid
            nlink,
            0, // mtime: fixed, so builds are reproducible
            data.len() as u32,
            0, // devmajor
            0, // devminor
            rdev.0,
            rdev.1,
            name.len() as u32 + 1,
            0, // check
        ];
        self.buf.extend_from_slice(b"070701");
        for f in fields {
            write!(self.buf, "{f:08x}").unwrap();
        }
        self.buf.extend_from_slice(name.as_bytes());
        self.buf.push(0);
        self.pad();
        self.buf.extend_from_slice(data);
        self.pad();
    }

    fn pad(&mut self) {
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.ino = 0;
        self.entry("TRAILER!!!", 0, 1, (0, 0), &[]);
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the pinned XSH runtime; see docs/development.md"]
    fn guest_xsh_matches_cpio_and_build_failure_behavior() {
        use std::os::unix::fs::PermissionsExt;

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let xsh = PathBuf::from(std::env::var_os("CTRS_XSH").expect("set CTRS_XSH to the pinned XSH runtime"));
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("scripts/guest.xsh");
        let work_path = std::env::temp_dir().join(format!("ctrs xsh guest {}", std::process::id()));
        fs::create_dir(&work_path).unwrap();
        let work = Scratch(work_path);
        let input = work.0.join("init");
        let output = work.0.join("initramfs.cpio");
        for size in 0..=9 {
            let init: Vec<u8> = (0..size).map(|n| (n * 29) as u8).collect();
            fs::write(&input, &init).unwrap();
            let status = Command::new(&xsh).arg(&script).args(["--", "pack"]).arg(&input).arg(&output).status().unwrap();
            assert!(status.success());
            let mut expected = Cpio::default();
            for dir in ["dev", "proc", "sys", "run", "tmp", "etc"] {
                expected.dir(dir);
            }
            expected.char_dev("dev/console", 0o600, 5, 1);
            expected.file("init", 0o755, &init);
            assert_eq!(fs::read(&output).unwrap(), expected.finish(), "payload length {size}");
        }
        fs::write(&output, b"previous archive").unwrap();
        let missing = work.0.join("missing");
        let status = Command::new(&xsh).arg(&script).args(["--", "pack"]).arg(&missing).arg(&output).status().unwrap();
        assert!(!status.success());
        assert_eq!(fs::read(&output).unwrap(), b"previous archive");
        let status = Command::new(&xsh).arg(&script).args(["--", "pack"]).arg(&input).arg(&work.0).status().unwrap();
        assert!(!status.success());

        let bin = work.0.join("bin");
        fs::create_dir(&bin).unwrap();
        let cargo = bin.join("cargo");
        fs::write(&cargo, format!("#!{}\nfp\"{{e\"CTRS_TEST_ARGS\"?}}\".write(args.join(\"\\n\"))\nexit 17 if e\"CTRS_TEST_FAIL\"? == \"1\"\n", xsh.display())).unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let root = work.0.join("repo");
        let init = root.join("target/aarch64-unknown-linux-musl/release/ctrs-init");
        fs::create_dir_all(init.parent().unwrap()).unwrap();
        fs::write(&init, b"guest init\0\xff").unwrap();
        let capture = work.0.join("args");
        let path = std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let run = |fail: &str| Command::new(&xsh).arg(&script).args(["--", "build"]).arg(&root)
            .env("PATH", &path).env("CTRS_TEST_ARGS", &capture).env("CTRS_TEST_FAIL", fail).status().unwrap();
        assert!(run("0").success());
        assert_eq!(fs::read_to_string(&capture).unwrap(), "build\n--release\n-p\nctrs-init\n--target\naarch64-unknown-linux-musl");
        let built = root.join("guest/out/initramfs.cpio");
        let mut expected = Cpio::default();
        for dir in ["dev", "proc", "sys", "run", "tmp", "etc"] { expected.dir(dir); }
        expected.char_dev("dev/console", 0o600, 5, 1);
        expected.file("init", 0o755, b"guest init\0\xff");
        assert_eq!(fs::read(&built).unwrap(), expected.finish());
        fs::write(&built, b"previous archive").unwrap();
        assert!(!run("1").success());
        assert_eq!(fs::read(&built).unwrap(), b"previous archive");
        fs::remove_file(&init).unwrap();
        assert!(!run("0").success());
        assert_eq!(fs::read(&built).unwrap(), b"previous archive");
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn arch(task: &str, v: &[&str], default: Arch) -> Result<Arch, String> {
        parse(task, &args(v), default).map(|o| o.arch)
    }

    #[test]
    fn the_client_entrypoint_links_to_the_binary_and_replaces_a_stale_copy() {
        let dir = std::env::temp_dir().join(format!("xtask-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ctrs");
        fs::write(&bin, b"new build").unwrap();
        fs::write(dir.join("ctrs-client"), b"an old copy").unwrap();
        let link = link_client_entrypoint(&bin).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("ctrs"), "relative, so it follows the binary wherever both go");
        assert_eq!(fs::read(&link).unwrap(), b"new build");
        fs::write(&bin, b"rebuilt").unwrap();
        assert_eq!(fs::read(link_client_entrypoint(&bin).unwrap()).unwrap(), b"rebuilt");
        let names: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 2, "nothing staged is left: {names:?}");
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        assert!(link_client_entrypoint(&bin).is_err(), "a directory in the way fails rather than being replaced");
        assert!(!dir.join(".ctrs-client.new").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Options whose guest experiments were rejected or kept private
    /// (docs/decisions.md); enabling one needs a new recorded decision.
    #[test]
    fn guest_kernel_leaves_out_unpromoted_options() {
        let config = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest/kernel/ctrs.config")).unwrap();
        for option in ["CONFIG_SCHED_MC", "CONFIG_ARM64_USE_LSE_ATOMICS", "CONFIG_UPROBE_EVENTS", "CONFIG_PREEMPT", "CONFIG_HZ_1000"] {
            assert!(!config.lines().any(|l| l.trim() == format!("{option}=y")), "{option} is enabled");
        }
        assert!(!config.lines().any(|l| l.trim_start().trim_start_matches("# ").starts_with("CONFIG_HZ")), "CONFIG_HZ stays unset (250): a change needs the paired tick-cost measurement the 2026-12-18 decision asks for");
        assert!(config.lines().any(|l| l.trim() == "CONFIG_PREEMPT_LAZY=y"));
        assert!(config.lines().any(|l| l.trim() == "CONFIG_ARM64_4K_PAGES=y"), "the default kernel keeps 4 KiB pages");
        let pages = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest/kernel/ctrs-16k.config")).unwrap();
        let set: Vec<&str> = pages.lines().filter(|l| l.starts_with("CONFIG_")).collect();
        assert_eq!(set, ["CONFIG_ARM64_16K_PAGES=y"], "the 16 KiB kernel differs from the default only in its page size");
    }

    #[test]
    fn the_kernel_build_gets_the_pinned_tarball_and_version_from_the_host() {
        let source = parse_pinned_input("7.3.7 /cache/ctrs-inputs/linux-7.3.7.tar.xz\n").unwrap();
        assert_eq!(source, PinnedInput { version: "7.3.7".into(), path: "/cache/ctrs-inputs/linux-7.3.7.tar.xz".into() });
        let args = kernel_docker_args("KPAGES=4k", "ctrs-kbuild:/build", Path::new("/r/guest/kernel"), &source, Path::new("/r/guest/out")).unwrap();
        for want in ["KVER=7.3.7", "/cache/ctrs-inputs:/inputs:ro", "/r/guest/kernel:/src:ro", "KPAGES=4k"] {
            assert!(args.iter().any(|a| a == want), "{want} missing from {args:?}");
        }
        assert!(args.iter().all(|a| !a.contains("cdn.kernel.org")), "the build container downloads nothing: {args:?}");
        assert_eq!(args.last().map(String::as_str), Some("/src/build.sh"));
    }

    #[test]
    fn the_kernel_build_refuses_what_the_fetcher_did_not_pin() {
        for printed in ["", "7.3.7", "7.3.7 \n", " /x/linux-7.3.7.tar.xz"] {
            assert!(parse_pinned_input(printed).is_err(), "{printed:?}");
        }
        let wrong = PinnedInput { version: "7.3.7".into(), path: "/cache/linux-7.3.6.tar.xz".into() };
        assert!(kernel_docker_args("KPAGES=4k", "c:/build", Path::new("/s"), &wrong, Path::new("/o")).is_err());
        let bare = PinnedInput { version: "7.3.7".into(), path: "linux-7.3.7.tar.xz".into() };
        assert!(kernel_docker_args("KPAGES=4k", "c:/build", Path::new("/s"), &bare, Path::new("/o")).is_err());
    }

    /// The cached kernel tree after a patch's text changes (CTRS-256): the build used to reverse
    /// the current patches from the tree and then apply them, which fails once the text differs
    /// from what was applied. Runs the patch step of build.sh on a small tree.
    #[test]
    fn a_cached_kernel_tree_is_rebuilt_when_a_patch_changes() {
        // The Alpine image CI tests the Linux crates in has no patch; the macOS job runs this.
        if Command::new("patch").arg("--version").output().is_err() {
            eprintln!("skipped: patch is not installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("xtask-kernel-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (build, inputs, src) = (dir.join("build"), dir.join("inputs"), dir.join("src"));
        let tree = dir.join("tree/linux-9.9");
        for d in [&build, &inputs, &src.join("patches"), &tree.join("scripts")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(tree.join("Makefile"), "all:\n").unwrap();
        fs::write(tree.join("scripts/Kbuild.include"), "").unwrap();
        fs::write(tree.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let tar = Command::new("tar").arg("cJf").arg(inputs.join("linux-9.9.tar.xz")).arg("-C").arg(dir.join("tree")).arg("linux-9.9").status().unwrap();
        assert!(tar.success());
        // Patch 2 changes the file patch 1 creates, as the real series does.
        let first = |two: &str, line: &str| {
            format!("--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+{two}\n three\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+a\n+{line}\n")
        };
        let second = |from: &str, to: &str| format!("--- a/new.txt\n+++ b/new.txt\n@@ -1,2 +1,2 @@\n a\n-{from}\n+{to}\n");
        let write_patches = |one: String, two: String| {
            fs::write(src.join("patches/0001-first.patch"), one).unwrap();
            fs::write(src.join("patches/0002-second.patch"), two).unwrap();
        };
        let patch_step = || {
            let out = Command::new("sh")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest/kernel/build.sh"))
                .env("KVER", "9.9")
                .env("CTRS_KERNEL_PATCHES_ONLY", "1")
                .env("CTRS_KERNEL_BUILD", &build)
                .env("CTRS_KERNEL_INPUTS", &inputs)
                .env("CTRS_KERNEL_SRC", &src)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        };
        let read = |file: &str| fs::read_to_string(build.join("linux-9.9").join(file)).unwrap();

        write_patches(first("TWO", "b"), second("b", "B"));
        patch_step();
        assert_eq!((read("a.txt").as_str(), read("new.txt").as_str()), ("one\nTWO\nthree\n", "a\nB\n"));
        // Build output in the tree survives a build whose patches have not changed.
        fs::write(build.join("linux-9.9/built.o"), "object").unwrap();
        patch_step();
        assert_eq!(read("built.o"), "object", "the cached tree is kept while its patches are the same");

        write_patches(first("second", "beta"), second("beta", "BETA"));
        patch_step();
        assert_eq!((read("a.txt").as_str(), read("new.txt").as_str()), ("one\nsecond\nthree\n", "a\nBETA\n"));
        assert!(!build.join("linux-9.9/built.o").exists(), "a changed series rebuilds from the pristine tarball");

        // A tree cached before the stamp existed is extracted again, not trusted.
        fs::remove_file(build.join("linux-9.9.patches")).unwrap();
        fs::write(build.join("linux-9.9/built.o"), "object").unwrap();
        patch_step();
        assert_eq!(read("new.txt"), "a\nBETA\n");
        assert!(!build.join("linux-9.9/built.o").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn arch_aliases() {
        for (given, want) in [
            ("arm64", Arch::Arm64),
            ("aarch64", Arch::Arm64),
            ("amd64", Arch::X86_64),
            ("x86_64", Arch::X86_64),
            ("x86-64", Arch::X86_64),
            ("intel", Arch::X86_64),
        ] {
            assert_eq!(arch("linux", &["--arch", given], Arch::Arm64), Ok(want), "{given}");
        }
    }

    #[test]
    fn arch_defaults_follow_the_host() {
        assert_eq!(arch("linux", &[], Arch::X86_64), Ok(Arch::X86_64));
        assert_eq!(arch("linux", &[], Arch::Arm64), Ok(Arch::Arm64));
        assert_eq!(arch("linux", &["--arch", "arm64"], Arch::X86_64), Ok(Arch::Arm64));
    }

    #[test]
    fn the_mac_tasks_build_for_apple_silicon_only() {
        for task in ["guest", "kernel", "disk", "host", "all"] {
            for given in ["x86_64", "amd64", "intel", "arm64"] {
                let e = parse(task, &args(&["--arch", given]), Arch::Arm64).unwrap_err();
                assert!(e.contains("--arch") && e.contains("linux") && e.contains("Apple silicon"), "{task} --arch {given}: {e}");
            }
        }
        assert_eq!(GUEST_TARGET, "aarch64-unknown-linux-musl");
    }

    #[test]
    fn arch_refusals() {
        for given in ["--arch", "--arch banana", "--arch arm64 --arch amd64", "--arch arm64 --arch arm64", "--bogus", "-a arm64", "--arch arm64 --bogus"] {
            let parts: Vec<&str> = given.split_whitespace().collect();
            assert!(parse("linux", &args(&parts), Arch::Arm64).is_err(), "{given}");
        }
    }

    #[test]
    fn arch_error_names_the_flag_and_values() {
        let e = arch("linux", &["--arch", "banana"], Arch::Arm64).unwrap_err();
        assert!(e.contains("banana"));
        assert!(e.contains("arm64"));
        assert!(e.contains("x86_64"));
        let e = arch("linux", &["--arch"], Arch::Arm64).unwrap_err();
        assert!(e.contains("--arch"));
    }

    #[test]
    fn page_size_selects_the_kernel_variant() {
        let options = |v: &[&str]| parse("kernel", &args(v), Arch::Arm64);
        assert_eq!(options(&[]).map(|o| o.page_size), Ok(PageSize::K4));
        for given in ["16k", "16384"] {
            assert_eq!(options(&["--page-size", given]), Ok(Options { arch: Arch::Arm64, page_size: PageSize::K16 }), "{given}");
        }
        for given in ["4k", "4096"] {
            assert_eq!(options(&["--page-size", given]).map(|o| o.page_size), Ok(PageSize::K4), "{given}");
        }
    }

    #[test]
    fn page_size_refusals() {
        for (task, given) in [
            ("kernel", "--page-size"),
            ("kernel", "--page-size 64k"),
            ("kernel", "--page-size 16K"),
            ("kernel", "--page-size 16k --page-size 16k"),
            ("kernel", "--arch x86_64 --page-size 16k"),
            ("kernel", "--page-size 16k --arch amd64"),
            ("guest", "--page-size 16k"),
            ("host", "--page-size 4k"),
        ] {
            let parts: Vec<&str> = given.split_whitespace().collect();
            assert!(parse(task, &args(&parts), Arch::Arm64).is_err(), "{task} {given}");
        }
        let e = parse("kernel", &args(&["--page-size", "64k"]), Arch::Arm64).unwrap_err();
        assert!(e.contains("64k") && e.contains("16k"), "{e}");
    }

    #[test]
    fn cache_sources_are_volumes_unless_a_directory_is_named() {
        assert_eq!(cache_source(None, "ctrs-cargo-amd64"), "ctrs-cargo-amd64");
        assert_eq!(cache_source(Some(Path::new("/tmp/c")), "ctrs-cargo-amd64"), "/tmp/c/ctrs-cargo-amd64");
        for arch in [Arch::Arm64, Arch::X86_64] {
            assert_ne!(arch.linux_cache(), arch.linux_git_cache());
        }
        assert_ne!(Arch::Arm64.linux_git_cache(), Arch::X86_64.linux_git_cache());
    }

    #[test]
    fn triples_and_paths_are_target_specific() {
        assert_eq!(Arch::Arm64.linux_out(), "linux");
        assert_eq!(Arch::X86_64.linux_out(), "linux-x86_64");
        assert_eq!(Arch::Arm64.linux_cache(), "ctrs-cargo-aarch64-musl");
        assert_eq!(Arch::X86_64.linux_cache(), "ctrs-cargo-amd64");
    }
}
