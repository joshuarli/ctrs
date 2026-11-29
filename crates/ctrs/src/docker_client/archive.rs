//! Image and container archives: `save`, `load`, `import` and `export`,
//! from Docker's `cli/command/image` and `container/export.go`. Archives
//! stream in fixed-size pieces in both directions, so memory does not grow
//! with their size.
//!
//! `-o FILE` writes as Docker's `atomicwriter` does: a temporary file
//! beside the target, mode 0600, renamed over the target only when the
//! whole archive arrived. Two deliberate differences: an archive that
//! breaks off, or a SIGINT, SIGTERM, SIGHUP or SIGQUIT, leaves no file
//! (Docker renames what it has), and the temporary file is removed before
//! the process dies by that signal.

use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;

use super::api::Query;
use super::flags::Spec;
use super::opts;
use super::opts::Out;
use super::opts::Platform;
use super::progress;
use super::reference::Named;
use super::transport::RequestBody;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Exit;
use super::Failure;

const SAVE_FLAGS: &[Spec] = &[Spec::value("output", Some('o'), "string"), Spec::value("platform", None, "strings")];
const LOAD_FLAGS: &[Spec] = &[Spec::value("input", Some('i'), "string"), Spec::value("platform", None, "strings"), Spec::bool("quiet", Some('q'))];
const IMPORT_FLAGS: &[Spec] = &[Spec::value("change", Some('c'), "list"), Spec::value("message", Some('m'), "string"), Spec::value("platform", None, "string")];
const EXPORT_FLAGS: &[Spec] = &[Spec::value("output", Some('o'), "string")];

const SAVE: CommandSpec = CommandSpec { path: "save", usage: "save [OPTIONS] IMAGE [IMAGE...]", help: SAVE_HELP, flags: SAVE_FLAGS, arity: Arity::AtLeast(1), interspersed: true, older_help: Some(("1.48", SAVE_HELP_OLD)) };
const IMAGE_SAVE: CommandSpec = CommandSpec { path: "image save", usage: "image save [OPTIONS] IMAGE [IMAGE...]", help: SAVE_HELP, flags: SAVE_FLAGS, arity: Arity::AtLeast(1), interspersed: true, older_help: Some(("1.48", SAVE_HELP_OLD)) };
const LOAD: CommandSpec = CommandSpec { path: "load", usage: "load [OPTIONS]", help: LOAD_HELP, flags: LOAD_FLAGS, arity: Arity::None, interspersed: true, older_help: Some(("1.48", LOAD_HELP_OLD)) };
const IMAGE_LOAD: CommandSpec = CommandSpec { path: "image load", usage: "image load [OPTIONS]", help: LOAD_HELP, flags: LOAD_FLAGS, arity: Arity::None, interspersed: true, older_help: Some(("1.48", LOAD_HELP_OLD)) };
const IMPORT: CommandSpec = CommandSpec { path: "import", usage: "import [OPTIONS] file|URL|- [REPOSITORY[:TAG]]", help: IMPORT_HELP, flags: IMPORT_FLAGS, arity: Arity::AtLeast(1), interspersed: true, older_help: None };
const IMAGE_IMPORT: CommandSpec = CommandSpec { path: "image import", usage: "image import [OPTIONS] file|URL|- [REPOSITORY[:TAG]]", help: IMPORT_HELP, flags: IMPORT_FLAGS, arity: Arity::AtLeast(1), interspersed: true, older_help: None };
const EXPORT: CommandSpec = CommandSpec { path: "export", usage: "export [OPTIONS] CONTAINER", help: EXPORT_HELP, flags: EXPORT_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const CONTAINER_EXPORT: CommandSpec = CommandSpec { path: "container export", usage: "container export [OPTIONS] CONTAINER", help: EXPORT_HELP, flags: EXPORT_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };

/// Each read and write of an archive.
const CHUNK: usize = 256 * 1024;

pub fn save(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_save(cli, &SAVE, args)
}

pub fn image_save(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_save(cli, &IMAGE_SAVE, args)
}

/// Platforms as JSON query values, each once, as `encodePlatforms` does.
fn platform_values(values: &[String]) -> Result<Vec<String>, Failure> {
    let mut out = Vec::new();
    for v in values {
        let json = Platform::parse(v).map_err(|e| Failure::general(format!("invalid platform: {e}")))?.json();
        if !out.contains(&json) {
            out.push(json);
        }
    }
    Ok(out)
}

fn run_save(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let platforms = opts::string_slice(&parsed.all("platform")).map_err(|e| opts::invalid_flag(cli, spec, opts::flag(SAVE_FLAGS, "platform"), parsed.last("platform").unwrap_or(""), &e))?;
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.48")?;
    let platforms = platform_values(&platforms)?;
    let output = parsed.last("output").unwrap_or("").to_owned();
    let target = open_output(&output, "failed to save image")?;
    let mut query = Query::new();
    for name in &parsed.args {
        query.push("names", name.clone());
    }
    if !platforms.is_empty() {
        let api = cli.api()?;
        api.ping();
        if super::api::version_less(api.version(), "1.48") {
            return Err(Failure::general(format!("\"platform\" requires API version 1.48, but the Docker daemon API version is {}", api.version())));
        }
    }
    for p in platforms {
        query.push("platform", p);
    }
    let api = cli.api()?;
    let response = api.get("/images/get", &query)?;
    copy_out(cli, response.body, target)
}

pub fn export(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_export(cli, &EXPORT, args)
}

pub fn container_export(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_export(cli, &CONTAINER_EXPORT, args)
}

fn run_export(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let output = parsed.last("output").unwrap_or("").to_owned();
    let target = open_output(&output, "failed to export container")?;
    let id = parsed.args[0].trim().to_owned();
    if id.is_empty() {
        return Err(Failure::general("invalid container name or ID: value is empty"));
    }
    let api = cli.api()?;
    let response = api.get(&format!("/containers/{id}/export"), &Query::new())?;
    copy_out(cli, response.body, target)
}

/// Where an archive goes: stdout, unless it is a terminal, or a file.
enum Target {
    Stdout,
    File(AtomicFile),
}

fn open_output(output: &str, context: &str) -> Result<Target, Failure> {
    if output.is_empty() {
        if opts::is_terminal(1) {
            return Err(Failure::general("cowardly refusing to save to a terminal. Use the -o flag or redirect"));
        }
        return Ok(Target::Stdout);
    }
    AtomicFile::create(Path::new(output)).map(Target::File).map_err(|e| Failure::general(format!("{context}: {e}")))
}

/// Copies the archive to its target. A file target is committed only
/// when the archive arrived whole, and removed on a signal.
fn copy_out(cli: &mut Cli, mut body: impl Read, target: Target) -> Result<(), Failure> {
    match target {
        Target::Stdout => {
            let mut buf = vec![0; CHUNK];
            loop {
                let n = match body.read(&mut buf) {
                    Ok(0) => return Ok(()),
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(Failure::general(e.to_string())),
                };
                cli.out_bytes(&buf[..n])?;
            }
        }
        Target::File(mut file) => {
            let guard = SignalGuard::install();
            let mut buf = vec![0; CHUNK];
            let result = loop {
                if let Some(signal) = guard.signal() {
                    break Err(Failure { exit: Exit::Signal(signal), message: String::new() });
                }
                let n = match body.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => break Err(Failure::general(e.to_string())),
                };
                if let Err(e) = file.write(&buf[..n]) {
                    break Err(Failure::general(super::errno_text(&e)));
                }
            };
            match result {
                Ok(()) => file.commit().map_err(|e| Failure::general(super::errno_text(&e))),
                Err(e) => {
                    file.abandon();
                    Err(e)
                }
            }
        }
    }
}

/// `atomicwriter`: a temporary file in the target's directory, renamed
/// over the target by [`AtomicFile::commit`].
struct AtomicFile {
    temp: PathBuf,
    target: PathBuf,
    file: Option<File>,
    written: bool,
}

impl AtomicFile {
    fn create(path: &Path) -> Result<AtomicFile, String> {
        validate_destination(path)?;
        let target = std::path::absolute(path).map_err(|e| super::errno_text(&e))?;
        let dir = target.parent().map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        for attempt in 0..100u32 {
            let temp = dir.join(format!(".tmp-{base}{}{attempt}", std::process::id()));
            let opened = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)
            };
            match opened {
                Ok(file) => return Ok(AtomicFile { temp, target, file: Some(file), written: false }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("open {}: {}", temp.display(), super::errno_text(&e))),
            }
        }
        Err(format!("open {}: file exists", dir.display()))
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.written = true;
        self.file.as_mut().expect("open until commit or abandon").write_all(data)
    }

    fn commit(mut self) -> io::Result<()> {
        let file = self.file.take().expect("open until commit or abandon");
        let synced = file.sync_all();
        drop(file);
        let result = synced.and_then(|()| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.temp, std::fs::Permissions::from_mode(0o600))?;
            if self.written { std::fs::rename(&self.temp, &self.target) } else { Ok(()) }
        });
        self.remove_temp();
        result
    }

    fn abandon(mut self) {
        self.file.take();
        self.remove_temp();
    }

    fn remove_temp(&self) {
        if let Err(e) = std::fs::remove_file(&self.temp)
            && e.kind() != io::ErrorKind::NotFound
        {
            let _ = writeln!(io::stderr(), "WARNING: could not remove {}: {}", self.temp.display(), super::errno_text(&e));
        }
    }
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        if self.file.is_some() {
            self.file.take();
            self.remove_temp();
        }
    }
}

/// `validateDestination`.
fn validate_destination(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::PermissionsExt;
    if path.as_os_str().is_empty() {
        return Err("file name is empty".to_owned());
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty() && *d != Path::new(".") && *d != Path::new("..")) {
        match std::fs::metadata(dir) {
            Err(e) => return Err(format!("invalid output path: stat {}: {}", dir.display(), super::errno_text(&e))),
            Ok(meta) if !meta.is_dir() => return Err(format!("invalid output path: stat {}: not a directory", dir.display())),
            Ok(_) => {}
        }
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("failed to stat output path: lstat {}: {}", path.display(), super::errno_text(&e))),
    };
    let kind = meta.file_type();
    let mode = meta.permissions().mode();
    if kind.is_dir() {
        return Err("cannot write to a directory".to_owned());
    }
    if kind.is_symlink() {
        return Err("cannot write to a symbolic link directly".to_owned());
    }
    if kind.is_fifo() {
        return Err("cannot write to a named pipe (FIFO)".to_owned());
    }
    if kind.is_socket() {
        return Err("cannot write to a socket".to_owned());
    }
    if kind.is_char_device() {
        return Err("cannot write to a character device file".to_owned());
    }
    if kind.is_block_device() {
        return Err("cannot write to a block device file".to_owned());
    }
    if mode & 0o4000 != 0 {
        return Err("cannot write to a setuid file".to_owned());
    }
    if mode & 0o2000 != 0 {
        return Err("cannot write to a setgid file".to_owned());
    }
    if mode & 0o1000 != 0 {
        return Err("cannot write to a sticky bit file".to_owned());
    }
    Ok(())
}

static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn note_signal(signal: libc::c_int) {
    INTERRUPTED.store(signal, Ordering::Relaxed);
}

/// SIGINT, SIGTERM, SIGHUP and SIGQUIT handlers, without `SA_RESTART`,
/// so that a blocked read returns and the copy can clean up; the previous
/// handlers come back on drop, and the process then dies by the signal.
struct SignalGuard {
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

impl SignalGuard {
    fn install() -> SignalGuard {
        INTERRUPTED.store(0, Ordering::Relaxed);
        let mut previous = Vec::new();
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            // SAFETY: `sigaction` is a plain C struct; all-zero bits are a
            // valid value with an empty mask and no flags.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // SAFETY: as above.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: both pointers are to live locals; the handler only
            // stores to an atomic, which is async-signal-safe.
            if unsafe { libc::sigaction(signal, &raw const action, &raw mut old) } == 0 {
                previous.push((signal, old));
            }
        }
        SignalGuard { previous }
    }

    fn signal(&self) -> Option<i32> {
        match INTERRUPTED.load(Ordering::Relaxed) {
            0 => None,
            s => Some(s),
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, old) in &self.previous {
            // SAFETY: restores the action sigaction returned for this
            // signal; the pointer is to a live value.
            unsafe { libc::sigaction(*signal, old, std::ptr::null_mut()) };
        }
    }
}

pub fn load(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_load(cli, &LOAD, args)
}

pub fn image_load(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_load(cli, &IMAGE_LOAD, args)
}

fn run_load(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let platforms = opts::string_slice(&parsed.all("platform")).map_err(|e| opts::invalid_flag(cli, spec, opts::flag(LOAD_FLAGS, "platform"), parsed.last("platform").unwrap_or(""), &e))?;
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.48")?;
    let input = parsed.last("input").unwrap_or("").to_owned();
    let mut source: Box<dyn Read> = if input.is_empty() {
        if opts::is_terminal(0) {
            return Err(Failure::general("requested load from stdin, but stdin is empty"));
        }
        Box::new(io::stdin())
    } else {
        Box::new(File::open(&input).map_err(|e| Failure::general(format!("open {input}: {}", super::errno_text(&e))))?)
    };
    let mut query = Query::new();
    query.push("quiet", if parsed.bool("quiet") || !opts::is_terminal(1) { "1" } else { "0" });
    let platforms = platform_values(&platforms)?;
    if !platforms.is_empty() {
        let api = cli.api()?;
        api.ping();
        if super::api::version_less(api.version(), "1.48") {
            return Err(Failure::general(format!("\"platform\" requires API version 1.48, but the Docker daemon API version is {}", api.version())));
        }
    }
    for p in platforms {
        query.push("platform", p);
    }
    let api = cli.api()?;
    let response = api.request("POST", "/images/load", &query, RequestBody::Stream { content_type: "application/x-tar", reader: &mut *source })?;
    progress::display(cli, response.body, &Out::Stdout, |_| {})
}

pub fn import(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_import(cli, &IMPORT, args)
}

pub fn image_import(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_import(cli, &IMAGE_IMPORT, args)
}

fn run_import(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.32")?;
    let source_name = parsed.args[0].clone();
    let reference = parsed.args.get(1).cloned().unwrap_or_default();
    let (mut source, from_src): (Option<Box<dyn Read>>, String) = if source_name == "-" {
        (Some(Box::new(io::stdin())), "-".to_owned())
    } else if source_name.starts_with("https://") || source_name.starts_with("http://") {
        (None, source_name.clone())
    } else {
        let file = File::open(&source_name).map_err(|e| Failure::general(format!("open {source_name}: {}", super::errno_text(&e))))?;
        (Some(Box::new(file)), "-".to_owned())
    };
    let platform = match parsed.last("platform").map(str::to_owned).or_else(|| cli.env.get("DOCKER_DEFAULT_PLATFORM").map(str::to_owned)) {
        Some(p) if !p.is_empty() => Some(Platform::parse(&p).map_err(Failure::general)?),
        _ => None,
    };
    if !reference.is_empty() {
        Named::parse(&reference).map_err(Failure::general)?;
    }
    let mut query = Query::new();
    query.push("fromSrc", from_src);
    if !reference.is_empty() {
        query.push("repo", reference);
    }
    let message = parsed.last("message").unwrap_or("");
    if !message.is_empty() {
        query.push("message", message);
    }
    if let Some(p) = platform.filter(|p| !p.os.is_empty()) {
        query.push("platform", p.path());
    }
    for change in parsed.all("change") {
        query.push("changes", change);
    }
    let body = match &mut source {
        Some(reader) => RequestBody::Stream { content_type: "", reader: &mut **reader },
        None => RequestBody::Empty,
    };
    let api = cli.api()?;
    let response = api.request("POST", "/images/create", &query, body)?;
    progress::display(cli, response.body, &Out::Stdout, |_| {})
}

const EXPORT_HELP: &str = "Export a container's filesystem as a tar archive

Aliases:
  {program} container export, {program} export

Options:
  -o, --output string   Write to a file, instead of STDOUT
";

const IMPORT_HELP: &str = "Import the contents from a tarball to create a filesystem image

Aliases:
  {program} image import, {program} import

Options:
  -c, --change list       Apply Dockerfile instruction to the created image
  -m, --message string    Set commit message for imported image
      --platform string   Set platform if server is multi-platform capable
";

const LOAD_HELP: &str = "Load an image from a tar archive or STDIN

Aliases:
  {program} image load, {program} load

Options:
  -i, --input string       Read from tar archive file, instead of STDIN
      --platform strings   Load only the given platform(s). Formatted as
                           a comma-separated list of
                           \"os[/arch[/variant]]\" (e.g.,
                           \"linux/amd64,linux/arm64/v8\").
  -q, --quiet              Suppress the load output
";

const LOAD_HELP_OLD: &str = "Load an image from a tar archive or STDIN

Aliases:
  {program} image load, {program} load

Options:
  -i, --input string   Read from tar archive file, instead of STDIN
  -q, --quiet          Suppress the load output
";

const SAVE_HELP: &str = "Save one or more images to a tar archive (streamed to STDOUT by default)

Aliases:
  {program} image save, {program} save

Options:
  -o, --output string      Write to a file, instead of STDOUT
      --platform strings   Save only the given platform(s). Formatted as
                           a comma-separated list of
                           \"os[/arch[/variant]]\" (e.g.,
                           \"linux/amd64,linux/arm64/v8\")
";

const SAVE_HELP_OLD: &str = "Save one or more images to a tar archive (streamed to STDOUT by default)

Aliases:
  {program} image save, {program} save

Options:
  -o, --output string   Write to a file, instead of STDOUT
";
