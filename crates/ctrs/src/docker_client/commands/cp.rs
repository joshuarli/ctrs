//! `cp`: Docker's `cli/command/container/cp.go` and go-archive's
//! `copy.go`. Archives stream in both directions through fixed buffers:
//! from the engine into the destination tree (or to stdout for `-`), and
//! from a walk of the local source (or stdin for `-`) into the request.

use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use super::super::api::Api;
use super::super::api::ApiError;
use super::super::api::Query;
use super::super::flags::Spec;
use super::super::format;
use super::super::streams;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::transport::RequestBody;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::help;
use super::tar;
use super::tar::Rebase;

const FLAGS: &[Spec] = &[Spec::bool("archive", Some('a')), Spec::bool("follow-link", Some('L')), Spec::bool("quiet", Some('q'))];

const CP: super::super::CommandSpec = super::super::CommandSpec {
    path: "cp",
    usage: "cp [OPTIONS] CONTAINER:SRC_PATH DEST_PATH|-\n\t{program} cp [OPTIONS] SRC_PATH|- CONTAINER:DEST_PATH",
    help: help::CP,
    flags: FLAGS,
    arity: Arity::Exactly(2),
    interspersed: true,
    older_help: None,
};
const CONTAINER_CP: super::super::CommandSpec = super::super::CommandSpec {
    path: "container cp",
    usage: "container cp [OPTIONS] CONTAINER:SRC_PATH DEST_PATH|-\n\t{program} cp [OPTIONS] SRC_PATH|- CONTAINER:DEST_PATH",
    help: help::CP,
    flags: FLAGS,
    arity: Arity::Exactly(2),
    interspersed: true,
    older_help: None,
};

pub fn cp(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_cp(cli, &CP, args)
}

pub fn container_cp(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_cp(cli, &CONTAINER_CP, args)
}

const MODE_DIR: u64 = 1 << 31;
const MODE_SYMLINK: u64 = 1 << 27;
const MODE_DEVICE: u64 = 1 << 26;
const MODE_IRREGULAR: u64 = 1 << 19;

/// Go's `path/filepath.Clean` on Unix.
pub fn clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let rooted = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|p| *p != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            p => out.push(p),
        }
    }
    let joined = out.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

/// Go's `filepath.Base`.
fn base(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

/// Go's `filepath.Dir`.
fn dir(path: &str) -> String {
    let at = path.rfind('/').map_or(0, |i| i + 1);
    clean(&path[..at])
}

fn join(a: &str, b: &str) -> String {
    clean(&format!("{a}/{b}"))
}

fn has_trailing_separator(path: &str) -> bool {
    path.ends_with('/')
}

fn specifies_current_dir(path: &str) -> bool {
    base(path) == "."
}

/// go-archive's `SplitPathDirEntry`.
fn split_dir_entry(path: &str) -> (String, String) {
    let mut cleaned = clean(path);
    if specifies_current_dir(path) {
        cleaned.push_str("/.");
    }
    (dir(&cleaned), base(&cleaned))
}

/// go-archive's `PreserveTrailingDotOrSeparator`.
fn preserve_trailing(cleaned: &str, original: &str) -> String {
    let mut out = cleaned.to_owned();
    if !specifies_current_dir(&out) && specifies_current_dir(original) {
        if !has_trailing_separator(&out) {
            out.push('/');
        }
        out.push('.');
    }
    if !has_trailing_separator(&out) && has_trailing_separator(original) {
        out.push('/');
    }
    out
}

/// go-archive's `GetRebaseName`.
fn rebase_name(path: &str, resolved: &str) -> (String, String) {
    let mut resolved = resolved.to_owned();
    if specifies_current_dir(path) && !specifies_current_dir(&resolved) {
        resolved.push_str("/.");
    }
    if has_trailing_separator(path) && !has_trailing_separator(&resolved) {
        resolved.push('/');
    }
    let name = if base(path) != base(&resolved) { base(path) } else { String::new() };
    (resolved, name)
}

/// Docker's `splitCpArg`.
fn split_arg(arg: &str) -> (String, String) {
    if arg.starts_with('/') {
        return (String::new(), arg.to_owned());
    }
    match arg.split_once(':') {
        Some((container, path)) if !container.starts_with('.') => (container.to_owned(), path.to_owned()),
        _ => (String::new(), arg.to_owned()),
    }
}

fn resolve_local(path: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let absolute = if path.starts_with('/') { clean(path) } else { clean(&format!("{}/{path}", cwd.display())) };
    preserve_trailing(&absolute, path)
}

/// A path's stat as the engine reports it in `X-Docker-Container-Path-Stat`.
#[derive(Debug, Default)]
struct PathStat {
    mode: u64,
    size: u64,
    link_target: String,
}

fn path_stat(response: &super::super::transport::Response) -> Result<PathStat, String> {
    let encoded = response.header("X-Docker-Container-Path-Stat").unwrap_or("");
    let decoded = base64_std(encoded).ok_or_else(|| "unable to decode container path stat header: illegal base64 data".to_owned())?;
    let v: Value = serde_json::from_slice(&decoded).map_err(|e| format!("unable to decode container path stat header: {e}"))?;
    Ok(PathStat {
        mode: v.get("mode").and_then(Value::as_u64).unwrap_or(0),
        size: v.get("size").and_then(Value::as_u64).unwrap_or(0),
        link_target: v.get("linkTarget").and_then(Value::as_str).unwrap_or("").to_owned(),
    })
}

fn base64_std(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn stat(api: &mut Api, container: &str, path: &str) -> Result<PathStat, ApiError> {
    let id = super::trim_id("container", container)?;
    let mut query = Query::new();
    query.push("path", path);
    let response = api.request("HEAD", &format!("/containers/{id}/archive"), &query, RequestBody::Empty)?;
    path_stat(&response).map_err(ApiError::Protocol)
}

/// Docker's `ValidateOutputPath`.
fn validate_output(path: &str) -> Result<(), Failure> {
    let parent = dir(&clean(path));
    if !parent.is_empty() && parent != "." && std::fs::metadata(&parent).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Err(Failure::general(format!("invalid output path: directory {parent:?} does not exist")));
    }
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Failure::general(format!("stat {path}: {}", super::super::errno_text(&e)))),
        Ok(m) if m.is_dir() || m.is_file() => Ok(()),
        Ok(m) => {
            use std::os::unix::fs::FileTypeExt;
            let what = if m.file_type().is_block_device() || m.file_type().is_char_device() { "got a device" } else { "got an irregular file" };
            Err(Failure::general(format!("invalid output path: {path:?} must be a directory or a regular file: {what}")))
        }
    }
}

/// A reader that counts what passes through, for the progress line.
struct Counted<R> {
    inner: R,
    total: Arc<AtomicU64>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.total.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// `copyProgress`: on a terminal stderr, the bytes so far, redrawn every
/// 75 ms until `done`, then erased.
fn progress(header: &'static str, total: Arc<AtomicU64>, done: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    use std::io::Write as _;
    if !streams::STDERR.is_terminal() {
        return None;
    }
    let mut err = streams::STDERR;
    let _ = err.write_all(b"\x1b[s\x1b7Preparing to copy...");
    Some(std::thread::spawn(move || {
        let mut err = streams::STDERR;
        let _ = err.write_all(format!("\x1b[?25l\x1b[u\x1b8\x1b[2K{header}{}", format::human_size_precision(0.0, 3)).as_bytes());
        let mut last = 0;
        while !done.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(75));
            let n = total.load(Ordering::Relaxed);
            if n == last {
                continue;
            }
            let _ = err.write_all(format!("\x1b[{}G\x1b[0K{}", header.len() + 1, format::human_size_precision(n as f64, 3)).as_bytes());
            last += n;
        }
        let _ = err.write_all(b"\x1b[?25h\x1b[u\x1b8\x1b[2K");
    }))
}

fn summary(content: u64, transferred: u64, dest: &str) -> String {
    let size = |n: u64| format::human_size_precision(n as f64, 3);
    if content != transferred {
        return format!("Successfully copied {} (transferred {}) to {dest}\n", size(content), size(transferred));
    }
    format!("Successfully copied {} to {dest}\n", size(content))
}

fn run_cp(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitWithSignal)?;
    let (source, destination) = (parsed.args[0].clone(), parsed.args[1].clone());
    if source.is_empty() {
        return Err(Failure::general("source can not be empty"));
    }
    if destination.is_empty() {
        return Err(Failure::general("destination can not be empty"));
    }
    let quiet = if parsed.is_set("quiet") { parsed.bool("quiet") } else { !streams::STDOUT.is_terminal() };
    let (src_container, src_path) = split_arg(&source);
    let (dst_container, dst_path) = split_arg(&destination);
    let options = Options { follow: parsed.bool("follow-link"), copy_uid_gid: parsed.bool("archive"), quiet };
    match (src_container.is_empty(), dst_container.is_empty()) {
        (false, true) => from_container(cli, &options, &src_container, &src_path, &dst_path),
        (true, false) => to_container(cli, &options, &dst_container, &src_path, &dst_path),
        (false, false) => Err(Failure::general("copying between containers is not supported")),
        (true, true) => Err(Failure::general("must specify at least one container source")),
    }
}

#[derive(Debug)]
struct Options {
    follow: bool,
    copy_uid_gid: bool,
    quiet: bool,
}

fn from_container(cli: &mut Cli, options: &Options, container: &str, src: &str, dst: &str) -> Result<(), Failure> {
    let dst = if dst == "-" { dst.to_owned() } else { resolve_local(dst) };
    validate_output(&dst)?;
    let mut src = src.to_owned();
    let mut rebase = String::new();
    if options.follow
        && let Ok(s) = stat(cli.api()?, container, &src)
        && s.mode & MODE_SYMLINK != 0
    {
        let mut target = s.link_target.clone();
        if !target.starts_with('/') {
            target = join(&split_dir_entry(&src).0, &target);
        }
        (src, rebase) = rebase_name(&src, &target);
    }
    let id = super::trim_id("container", container)?;
    let mut query = Query::new();
    query.push("path", src.clone());
    let response = cli.api()?.get(&format!("/containers/{id}/archive"), &query)?;
    let path_info = path_stat(&response).map_err(|e| Failure::general(format!("unable to get resource stat from response: {e}")))?;
    let mut body = response.body;
    if dst == "-" {
        streams::copy_raw(&mut body, &mut streams::STDOUT.clone())?;
        return Ok(());
    }
    let src_is_dir = path_info.mode & MODE_DIR != 0;
    let total = Arc::new(AtomicU64::new(0));
    let counted = Counted { inner: body, total: Arc::clone(&total) };
    let mut rebases = Vec::new();
    let (_, src_base) = split_dir_entry(&src);
    if !rebase.is_empty() {
        rebases.push(Rebase::new(src_base.as_bytes(), rebase.as_bytes()));
    }
    let done = Arc::new(AtomicBool::new(false));
    let printer = if options.quiet { None } else { progress("Copying from container - ", Arc::clone(&total), Arc::clone(&done)) };
    let result = copy_to(counted, &src, src_is_dir, &rebase, &dst, rebases);
    done.store(true, Ordering::Relaxed);
    if let Some(p) = printer {
        let _ = p.join();
    }
    result?;
    if !options.quiet {
        let copied = total.load(Ordering::Relaxed);
        let reported = if src_is_dir { copied } else { path_info.size };
        cli.err(&summary(reported, copied, &dst))?;
    }
    Ok(())
}

/// go-archive's `CopyTo`: where an archive of `src` lands for `dst`, then
/// its extraction there.
fn copy_to(content: impl Read, src: &str, src_is_dir: bool, rebase: &str, dst: &str, mut rebases: Vec<Rebase>) -> Result<(), Failure> {
    let (exists, dst_is_dir, dst) = destination_info(dst)?;
    let (dst_dir, dst_base) = split_dir_entry(&dst);
    let (_, mut src_base) = split_dir_entry(src);
    if !rebase.is_empty() {
        src_base = rebase.to_owned();
    }
    let target = if exists && dst_is_dir {
        dst.clone()
    } else if exists && src_is_dir {
        return Err(Failure::general("cannot copy directory"));
    } else if !exists && !src_is_dir && (has_trailing_separator(&dst) || specifies_current_dir(&dst)) {
        return Err(Failure::general("no such directory"));
    } else {
        rebases.push(Rebase::new(src_base.as_bytes(), dst_base.as_bytes()));
        dst_dir
    };
    tar::unpack(content, Path::new(&clean(&target)), &rebases).map_err(|e| Failure::general(super::super::errno_text(&e)))
}

/// go-archive's `CopyInfoDestinationPath`: whether `path` exists, whether
/// it is a directory, and the path after following symbolic links.
fn destination_info(path: &str) -> Result<(bool, bool, String), Failure> {
    let mut path = path.to_owned();
    let original = path.clone();
    for n in 0.. {
        match std::fs::symlink_metadata(&path) {
            Ok(m) if !m.file_type().is_symlink() => return Ok((true, m.is_dir(), path)),
            Ok(_) => {
                if n > 10 {
                    return Err(Failure::general(format!("too many symlinks in {original}")));
                }
                let target = std::fs::read_link(&path).map_err(|e| Failure::general(format!("readlink {path}: {}", super::super::errno_text(&e))))?;
                let target = target.to_string_lossy().into_owned();
                path = if target.starts_with('/') { target } else { join(&split_dir_entry(&path).0, &target) };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (parent, _) = split_dir_entry(&path);
                return match std::fs::metadata(&parent) {
                    Err(e) => Err(Failure::general(format!("stat {parent}: {}", super::super::errno_text(&e)))),
                    Ok(m) if !m.is_dir() => Err(Failure::general("not a directory")),
                    Ok(_) => Ok((false, false, path)),
                };
            }
            Err(e) => return Err(Failure::general(format!("lstat {path}: {}", super::super::errno_text(&e)))),
        }
    }
    unreachable!("the loop returns")
}

fn to_container(cli: &mut Cli, options: &Options, container: &str, src: &str, dst: &str) -> Result<(), Failure> {
    let src = if src == "-" { src.to_owned() } else { resolve_local(src) };
    let mut dst_path = dst.to_owned();
    let (mut exists, mut dst_is_dir) = (false, false);
    if let Ok(s) = stat(cli.api()?, container, dst) {
        let mut s = Ok(s);
        if let Ok(first) = &s
            && first.mode & MODE_SYMLINK != 0
        {
            let mut target = first.link_target.clone();
            if !target.starts_with('/') {
                target = join(&split_dir_entry(dst).0, &target);
            }
            dst_path = target.clone();
            s = stat(cli.api()?, container, &target);
        }
        if let Ok(s) = s {
            if s.mode & MODE_DEVICE != 0 {
                return Err(Failure::general(format!("destination \"{container}:{dst}\" must be a directory or a regular file: got a device")));
            }
            if s.mode & MODE_IRREGULAR != 0 {
                return Err(Failure::general(format!("destination \"{container}:{dst}\" must be a directory or a regular file: got an irregular file")));
            }
            exists = true;
            dst_is_dir = s.mode & MODE_DIR != 0;
        }
    }
    let total = Arc::new(AtomicU64::new(0));
    let mut content_size: Option<u64> = None;
    let mut tar_stream;
    let mut stdin;
    let (content, resolved): (&mut dyn Read, String) = if src == "-" {
        if !dst_is_dir {
            return Err(Failure::general(format!("destination \"{container}:{dst}\" must be a directory")));
        }
        stdin = std::io::stdin().lock();
        (&mut stdin, dst_path.clone())
    } else {
        let (resolved_src, rebase) = source_info(&src, options.follow)?;
        let meta = std::fs::symlink_metadata(&resolved_src).map_err(|e| Failure::general(format!("lstat {resolved_src}: {}", super::super::errno_text(&e))))?;
        let src_is_dir = meta.is_dir();
        content_size = local_size(&resolved_src).ok();
        let (src_dir, src_base) = split_dir_entry(&resolved_src);
        let mut rebases = Vec::new();
        if !rebase.is_empty() {
            rebases.push(Rebase::new(src_base.as_bytes(), rebase.as_bytes()));
        }
        let named = if rebase.is_empty() { src_base.clone() } else { rebase.clone() };
        let (dst_dir, dst_base) = split_dir_entry(&dst_path);
        let target = if exists && dst_is_dir {
            dst_path.clone()
        } else if exists && src_is_dir {
            return Err(Failure::general("cannot copy directory"));
        } else if !exists && !src_is_dir && (has_trailing_separator(&dst_path) || specifies_current_dir(&dst_path)) {
            return Err(Failure::general("no such directory"));
        } else {
            rebases.push(Rebase::new(named.as_bytes(), dst_base.as_bytes()));
            dst_dir
        };
        tar_stream = Counted { inner: tar::TarStream::new(Path::new(&src_dir), src_base.as_bytes(), rebases), total: Arc::clone(&total) };
        (&mut tar_stream, target)
    };
    let id = super::trim_id("container", container)?;
    let mut query = Query::new();
    query.push("path", resolved);
    query.push("noOverwriteDirNonDir", "true");
    if options.copy_uid_gid {
        query.push("copyUIDGID", "true");
    }
    let done = Arc::new(AtomicBool::new(false));
    let printer = if options.quiet { None } else { progress("Copying to container - ", Arc::clone(&total), Arc::clone(&done)) };
    let result = cli.api()?.request("PUT", &format!("/containers/{id}/archive"), &query, RequestBody::Stream { content_type: "application/x-tar", reader: content });
    done.store(true, Ordering::Relaxed);
    if let Some(p) = printer {
        let _ = p.join();
    }
    result?;
    if !options.quiet {
        let copied = total.load(Ordering::Relaxed);
        cli.err(&summary(content_size.unwrap_or(copied), copied, &format!("{container}:{dst_path}")))?;
    }
    Ok(())
}

/// go-archive's `ResolveHostSourcePath`.
fn source_info(path: &str, follow: bool) -> Result<(String, String), Failure> {
    let eval = |p: &str| -> Result<String, Failure> {
        let target = if p.is_empty() { ".".to_owned() } else { p.to_owned() };
        std::fs::canonicalize(&target).map(|c| c.to_string_lossy().into_owned()).map_err(|e| Failure::general(format!("lstat {}: {}", clean(&target), super::super::errno_text(&e))))
    };
    if follow {
        let resolved = eval(path)?;
        return Ok(rebase_name(path, &resolved));
    }
    let at = path.rfind('/').map_or(0, |i| i + 1);
    let (dir_part, base_part) = path.split_at(at);
    let resolved_dir = eval(dir_part)?;
    let resolved = format!("{resolved_dir}/{base_part}");
    let rebase = if has_trailing_separator(path) && base(path) != base(&resolved) { base(path) } else { String::new() };
    Ok((resolved, rebase))
}

/// Docker's `localContentSize`: a regular file's size, or the sum over a
/// directory's regular files.
fn local_size(path: &str) -> std::io::Result<u64> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(if meta.is_file() { meta.len() } else { 0 });
    }
    let mut total = 0;
    let mut stack = vec![PathBuf::from(path)];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                total += entry.metadata()?.len();
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_split_and_clean_as_go_does() {
        assert_eq!(clean("/a/b/../c/"), "/a/c");
        assert_eq!(clean(""), ".");
        assert_eq!(base("/a/b/"), "b");
        assert_eq!(dir("/a/b"), "/a");
        assert_eq!(dir("b"), ".");
        assert_eq!(split_dir_entry("/a/b/."), ("/a/b".to_owned(), ".".to_owned()));
        assert_eq!(split_dir_entry("/a/b/"), ("/a".to_owned(), "b".to_owned()));
        assert_eq!(preserve_trailing("/a/b", "b/."), "/a/b/.");
        assert_eq!(preserve_trailing("/a/b", "b/"), "/a/b/");
        assert_eq!(split_arg("web:/etc/hosts"), ("web".to_owned(), "/etc/hosts".to_owned()));
        assert_eq!(split_arg("./web:x"), (String::new(), "./web:x".to_owned()));
        assert_eq!(split_arg("/abs:x"), (String::new(), "/abs:x".to_owned()));
        assert_eq!(rebase_name("/l/", "/t"), ("/t/".to_owned(), "l".to_owned()));
    }
}
