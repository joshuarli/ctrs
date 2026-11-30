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
//! `--arch x86_64` (or `intel`) makes guest, kernel, host and linux do the
//! Intel platform instead: an x86-64 guest in guest/out/x86_64, or an
//! x86-64 Linux binary in target/linux/.
//!
//! `kernel --page-size 16k` builds the opt-in 16 KiB base-page arm64 kernel,
//! guest/out/Image-16k, beside the default 4 KiB one.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[path = "../../guest/disk_capacity.rs"]
mod disk_capacity;

/// Which platform a build is for; `--arch` selects it. One flag, one value;
/// aliases map to one canonical value; unknown or conflicting flags are
/// refused before anything runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arch {
    Arm64,
    X86_64,
}

/// `x86_64` (`amd64`, `x86-64`, `intel`) selects Intel; `arm64` (`aarch64`)
/// selects ARM. macOS keeps its intentional ARM default; Linux follows the
/// host.
fn default_arch() -> Arch {
    if cfg!(target_os = "macos") {
        Arch::Arm64
    } else if cfg!(target_arch = "x86_64") {
        Arch::X86_64
    } else {
        Arch::Arm64
    }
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
/// after the task). One flag, one value; unknown flags, repeated flags, a
/// page size for any task but `kernel` and 16 KiB pages on x86-64 are errors.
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
    let options = Options { arch: arch.unwrap_or(default), page_size: page_size.unwrap_or_default() };
    if options.page_size == PageSize::K16 && options.arch != Arch::Arm64 {
        return Err("--page-size 16k is for the arm64 kernel only".into());
    }
    Ok(options)
}

impl Arch {
    fn guest_target(self) -> &'static str {
        match self {
            Arch::Arm64 => "aarch64-unknown-linux-musl",
            Arch::X86_64 => "x86_64-unknown-linux-musl",
        }
    }

    fn host_target(self) -> &'static str {
        match self {
            Arch::Arm64 => "aarch64-apple-darwin",
            Arch::X86_64 => "x86_64-apple-darwin",
        }
    }

    /// Where the Linux binaries land: target/linux/release for arm64,
    /// target/linux-x86_64/release for amd64.
    fn linux_out(self) -> &'static str {
        match self {
            Arch::Arm64 => "linux",
            Arch::X86_64 => "linux-x86_64",
        }
    }

    /// The cargo cache for the Linux build (separate per architecture).
    fn linux_cache(self) -> &'static str {
        match self {
            Arch::Arm64 => "ctrs-cargo-aarch64-musl",
            Arch::X86_64 => "ctrs-cargo-amd64",
        }
    }

    /// guest/out for Apple Silicon, guest/out/x86_64 for Intel.
    fn guest_out(self, root: &Path) -> io::Result<PathBuf> {
        let out = match self {
            Arch::Arm64 => root.join("guest/out"),
            Arch::X86_64 => root.join("guest/out/x86_64"),
        };
        fs::create_dir_all(&out)?;
        Ok(out)
    }

    /// Where the host binary lands: target/release when it is this Mac's own
    /// architecture (so `cargo run` and the Apple Silicon build stay as they
    /// were), target/<triple>/release when cross-built.
    fn host_bin(self, root: &Path) -> PathBuf {
        if self.native() { root.join("target/release/ctrs") } else { root.join("target").join(self.host_target()).join("release/ctrs") }
    }

    fn native(self) -> bool {
        (self == Arch::X86_64) == cfg!(target_arch = "x86_64")
    }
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
        "guest" => guest(&root, arch),
        "kernel" => kernel(&root, arch, page_size),
        "disk" => disk(&root),
        "host" => host(&root, arch),
        "linux" => linux(&root, arch),
        "all" => guest(&root, arch).and_then(|()| host(&root, arch)),
        _ => {
            eprintln!("usage: cargo xtask <guest|kernel|disk|host|linux|all> [--arch arm64|aarch64|amd64|x86_64|x86-64|intel] [kernel: --page-size 4k|16k]");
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

fn guest(root: &Path, arch: Arch) -> io::Result<()> {
    let target = arch.guest_target();
    // ctrs-init is pure Rust: rust-lld links it against Rust's own musl, as
    // .cargo/config.toml does for arm64. Set here, not there, so the Linux
    // engine build (which links C) keeps its own linker.
    run(Command::new(env!("CARGO"))
        .current_dir(root)
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .args(["build", "--release", "-p", "ctrs-init", "--target", target]))?;
    let init = fs::read(root.join("target").join(target).join("release/ctrs-init"))?;

    // Uncompressed on purpose: it is small, and the kernel skips decompression.
    let mut cpio = Cpio::default();
    for dir in ["dev", "proc", "sys", "run", "tmp", "etc"] {
        cpio.dir(dir);
    }
    // The kernel opens /dev/console for PID 1 before any filesystem is mounted.
    cpio.char_dev("dev/console", 0o600, 5, 1);
    cpio.file("init", 0o755, &init);
    let path = arch.guest_out(root)?.join("initramfs.cpio");
    fs::write(&path, cpio.finish())?;
    println!("{} ({} KiB)", path.display(), fs::metadata(&path)?.len() / 1024);
    Ok(())
}

/// The arm64 kernel builds in the cached tree in the `ctrs-kbuild` volume;
/// the 16 KiB one in `ctrs-kbuild-16k` and the x86-64 one in
/// `ctrs-kbuild-x86_64`, since each builds in its source tree. On Apple
/// Silicon the x86-64 kernel is cross-compiled.
fn kernel(root: &Path, arch: Arch, page_size: PageSize) -> io::Result<()> {
    let src = root.join("guest/kernel");
    let out = arch.guest_out(root)?;
    let (karch, kpages, cache) = match (arch, page_size) {
        (Arch::Arm64, PageSize::K4) => ("KARCH=arm64", "KPAGES=4k", "ctrs-kbuild:/build"),
        (Arch::Arm64, PageSize::K16) => ("KARCH=arm64", "KPAGES=16k", "ctrs-kbuild-16k:/build"),
        (Arch::X86_64, PageSize::K4) => ("KARCH=x86_64", "KPAGES=4k", "ctrs-kbuild-x86_64:/build"),
        (Arch::X86_64, PageSize::K16) => return Err(io::Error::other("16 KiB pages are for the arm64 kernel only")),
    };
    run(Command::new("docker").args([
        "run",
        "--rm",
        "-e",
        "DEBIAN_FRONTEND=noninteractive",
        "-e",
        karch,
        "-e",
        kpages,
        "-v",
        cache,
        "-v",
        &format!("{}:/src:ro", src.display()),
        "-v",
        &format!("{}:/out", out.display()),
        // Pinned by index digest (verified 2026-11-15); the mutable tag is not a release input.
        "debian:trixie@sha256:9c6e381421d0f48d1b8133e573f33c185ee16cbf505eda9c4a8a4791b25ea8a6",
        "sh",
        "/src/build.sh",
    ]))
}

/// A sparse 1 TiB ext4 image with lazily initialised inode tables: it uses a
/// few MB on the Mac until data is written. Each install copies it (an APFS
/// clone, so instant) into its data directory on first boot.
/// The same ext4 image serves both architectures.
fn disk(root: &Path) -> io::Result<()> {
    let out = Arch::Arm64.guest_out(root)?;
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

fn host(root: &Path, arch: Arch) -> io::Result<()> {
    let mut build = Command::new(env!("CARGO"));
    build.current_dir(root).args(["build", "--release", "-p", "ctrs"]);
    if !arch.native() {
        build.args(["--target", arch.host_target()]);
    }
    run(&mut build)?;
    let bin = arch.host_bin(root);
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
/// emulator for compilation. The cargo registry is cached per architecture.
fn linux(root: &Path, arch: Arch) -> io::Result<()> {
    linux_build(root, arch)
}

fn linux_build(root: &Path, arch: Arch) -> io::Result<()> {
    let out = arch.linux_out();
    let cache = arch.linux_cache();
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
            run(Command::new("docker")
                .args(["run", "--rm", "--platform", "linux/amd64", "-v"])
                .arg(format!("{}:/src", root.display()))
                .args([
                    "-v",
                    &format!("{cache}:/usr/local/cargo/registry"),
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
                    "rust:1.100.0-alpine@sha256:de1e0058543a81ed7b046629167db587c67a94bdf37cce14eb27f0ec83baaffb",
                    "sh",
                    "-c",
                    "apk add -q musl-dev && cargo build --release -p ctrs -p ctrs-init",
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
        assert!(config.lines().any(|l| l.trim() == "CONFIG_PREEMPT_VOLUNTARY=y"));
        assert!(config.lines().any(|l| l.trim() == "CONFIG_ARM64_4K_PAGES=y"), "the default kernel keeps 4 KiB pages");
        let pages = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest/kernel/ctrs-16k.config")).unwrap();
        let set: Vec<&str> = pages.lines().filter(|l| l.starts_with("CONFIG_")).collect();
        assert_eq!(set, ["CONFIG_ARM64_16K_PAGES=y"], "the 16 KiB kernel differs from the default only in its page size");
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
            assert_eq!(arch("guest", &["--arch", given], Arch::Arm64), Ok(want), "{given}");
        }
    }

    #[test]
    fn arch_defaults_follow_the_host() {
        assert_eq!(arch("host", &[], Arch::X86_64), Ok(Arch::X86_64));
        assert_eq!(arch("host", &[], Arch::Arm64), Ok(Arch::Arm64));
        assert_eq!(arch("kernel", &["--arch", "arm64"], Arch::X86_64), Ok(Arch::Arm64));
    }

    #[test]
    fn arch_refusals() {
        for given in ["--arch", "--arch banana", "--arch arm64 --arch amd64", "--arch arm64 --arch arm64", "--bogus", "-a arm64", "--arch arm64 --bogus"] {
            let parts: Vec<&str> = given.split_whitespace().collect();
            assert!(parse("kernel", &args(&parts), Arch::Arm64).is_err(), "{given}");
        }
    }

    #[test]
    fn arch_error_names_the_flag_and_values() {
        let e = arch("kernel", &["--arch", "banana"], Arch::Arm64).unwrap_err();
        assert!(e.contains("banana"));
        assert!(e.contains("arm64"));
        assert!(e.contains("x86_64"));
        let e = arch("kernel", &["--arch"], Arch::Arm64).unwrap_err();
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
    fn triples_and_paths_are_target_specific() {
        assert_eq!(Arch::Arm64.guest_target(), "aarch64-unknown-linux-musl");
        assert_eq!(Arch::X86_64.guest_target(), "x86_64-unknown-linux-musl");
        assert_eq!(Arch::Arm64.linux_out(), "linux");
        assert_eq!(Arch::X86_64.linux_out(), "linux-x86_64");
        assert_eq!(Arch::Arm64.linux_cache(), "ctrs-cargo-aarch64-musl");
        assert_eq!(Arch::X86_64.linux_cache(), "ctrs-cargo-amd64");
    }
}
