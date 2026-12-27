//! The guest's layer store: compressed layer blobs arrive from the host over
//! vsock and are unpacked once into `layers/<hex>/`, ready to be stacked by
//! overlayfs. A layer directory only appears, by rename, once it is complete,
//! and is only used once `<hex>.done` beside it says its files are on disk:
//! a VM that stops before the guest flushes can keep a layer's names but
//! lose its contents, leaving every file empty.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ctrs_proto::{LayerBegin, expansion_cap};
#[cfg(test)]
use ctrs_proto::LayerStored;

use super::inroot::{self, Last};
use super::sys;

pub fn hex(digest: &str) -> io::Result<&str> {
    let h = digest.strip_prefix("sha256:").unwrap_or(digest);
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad layer digest {digest}")));
    }
    Ok(h)
}

pub fn dir(root: &Path, digest: &str) -> io::Result<PathBuf> {
    Ok(root.join(hex(digest)?))
}

fn marker(root: &Path, digest: &str) -> io::Result<PathBuf> {
    Ok(root.join(format!("{}.done", hex(digest)?)))
}

pub fn present(root: &Path, digest: &str) -> bool {
    dir(root, digest).is_ok_and(|d| d.is_dir()) && marker(root, digest).is_ok_and(|m| m.is_file())
}

/// Reads exactly `begin.size` bytes of blob from `stream` and unpacks them.
/// The stream stays in sync even if unpacking fails part-way. Synchronous
/// reference path kept for tests; the agent stages then installs in a
/// forked child instead.
#[cfg(test)]
pub fn receive(stream: &mut impl Read, begin: &LayerBegin<'_>, root: &Path) -> io::Result<LayerStored> {
    let started = Instant::now();
    let blob = stage_blob(stream, begin, root, 0)?;
    let result = install_blob(root, begin.digest, begin.media_type, begin.size, &blob);
    let _ = fs::remove_file(&blob);
    result.map(|unpacked_bytes| LayerStored { unpacked_bytes, elapsed_ns: started.elapsed().as_nanos() as u64 })
}

/// A layer install handed to a forked child, which unpacks and installs
/// the compressed blob off the event loop. `seq` makes the staging name
/// unique so two queued jobs for the same digest cannot overwrite each
/// other's blob.
pub struct InstallJob {
    pub seq: u64,
    pub digest: String,
    pub media_type: String,
    pub size: u64,
    pub blob: Blob,
    pub started: Instant,
}

/// Where an install reads its compressed blob from.
pub enum Blob {
    /// Staged beside the layer store from the host connection, and
    /// removed once the install ends.
    Staged(PathBuf),
    /// The host's store file on the Mac share, read where it is.
    Shared(PathBuf),
}

/// What the agent reports back for one finished [`InstallJob`]; the
/// agent keys it by the job's `seq`, so the record does not repeat it.
pub struct InstallDone {
    pub digest: String,
    pub started: Instant,
    pub result: io::Result<u64>,
}

fn blob_tmp(root: &Path, digest: &str, seq: u64) -> io::Result<PathBuf> {
    Ok(root.join(format!(".blob-{seq}-{}", hex(digest)?)))
}

/// Reads exactly `begin.size` blob bytes from `stream` into a staging file
/// in the layer store. The stream stays in sync even on error: whatever
/// was not written is drained, so the next frame still lines up.
pub fn stage_blob(stream: &mut impl Read, begin: &LayerBegin<'_>, root: &Path, seq: u64) -> io::Result<PathBuf> {
    let blob = blob_tmp(root, begin.digest, seq)?;
    let _ = fs::remove_file(&blob);
    let result = (|| -> io::Result<()> {
        let mut limited = stream.take(begin.size);
        let written = fs::File::create(&blob).and_then(|mut file| {
            io::copy(&mut limited, &mut file)?;
            Ok(file.metadata()?.len())
        });
        // On a full disk too: the agent would read the rest of the blob as
        // the host's next request, and end, with every container.
        io::copy(&mut limited, &mut io::sink())?;
        if written? != begin.size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "layer blob shrank in transit"));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&blob);
    }
    result.map(|()| blob)
}

/// Unpacks a staged blob and installs it: the worker half of the receive
/// path. Returns the unpacked byte count.
pub fn install_blob(root: &Path, digest: &str, media_type: &str, size: u64, blob: &Path) -> io::Result<u64> {
    let tmp = root.join(format!(".tmp-{}", hex(digest)?));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let disk = fs::File::open(&tmp)?;
    let result = (|| -> io::Result<Unpacked> {
        let file = fs::File::open(blob)?;
        let len = file.metadata()?.len();
        if len != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("layer blob is {len} bytes, not {size}")));
        }
        unpack(&mut file.take(size), media_type, &tmp, size)
    })();
    match result.and_then(|unpacked| install(root, digest, &tmp, &disk, &dir(root, digest)?, &unpacked.unnamed).map(|()| unpacked.bytes)) {
        Ok(unpacked) => Ok(unpacked),
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

/// The forked child's half of an install: unpack, install, drop a staged
/// blob. Runs in a copy of the single-threaded agent, like the `docker cp`
/// children.
pub fn finish_job(root: &Path, job: &InstallJob) -> io::Result<u64> {
    match &job.blob {
        Blob::Staged(blob) => {
            let result = install_blob(root, &job.digest, &job.media_type, job.size, blob);
            let _ = fs::remove_file(blob);
            result
        }
        Blob::Shared(blob) => install_blob(root, &job.digest, &job.media_type, job.size, blob),
    }
}

/// A layer streamed while the host downloads it: the first frame of a
/// copy-port connection. Its blob is unpacked as it arrives into a staging
/// directory of this process's own, so it never meets another install of
/// the same layer, and is installed only once the host sends
/// [`ctrs_proto::LAYER_COMMIT`] after the blob's last byte, which it does
/// once the blob has passed its digest check. Returns the unpacked bytes.
pub fn receive_stream(stream: &mut (impl Read + Send), begin: &LayerBegin<'_>, root: &Path) -> io::Result<u64> {
    let tmp = root.join(format!(".tmp-{}-{}", hex(begin.digest)?, std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let disk = fs::File::open(&tmp)?;
    let result = (|| -> io::Result<Unpacked> {
        let mut blob = (&mut *stream).take(begin.size);
        let unpacked = unpack(&mut blob, begin.media_type, &tmp, begin.size)?;
        io::copy(&mut blob, &mut io::sink())?;
        if blob.limit() != 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the layer stream ended before its blob did"));
        }
        let mut verdict = [0u8; 1];
        stream.read_exact(&mut verdict)?;
        if verdict[0] != ctrs_proto::LAYER_COMMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the host did not confirm the layer's digest"));
        }
        Ok(unpacked)
    })();
    match result.and_then(|unpacked| install(root, begin.digest, &tmp, &disk, &dir(root, begin.digest)?, &unpacked.unnamed).map(|()| unpacked.bytes)) {
        Ok(unpacked) => Ok(unpacked),
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

/// Puts an unpacked layer in place: its files reach the disk first, then
/// the directory is renamed in, then the marker says it is whole. Installs
/// of one layer can run in several processes at once (an install child and
/// a streamed layer), so the check and the rename hold the store's lock.
/// The marker keeps the layer's `unnamed` directories, each ended by a NUL.
/// It is written beside `tmp` and renamed in too: [`present`] takes any
/// marker for a whole one, and a layer that is present isn't unpacked again.
///
/// `disk` is `tmp`, opened before anything was unpacked into it. The kernel
/// writes files out when it likes, and one that fails is told once to each
/// file open by then: opened only now, it would miss a failure that another
/// install's flush has been told of, and pass a layer whose files are lost.
fn install(root: &Path, digest: &str, tmp: &Path, disk: &fs::File, final_dir: &Path, unnamed: &BTreeSet<PathBuf>) -> io::Result<()> {
    if present(root, digest) {
        let _ = fs::remove_dir_all(tmp);
        return Ok(());
    }
    let mut list = tmp.as_os_str().to_owned();
    list.push(".done");
    let installed = (|| {
        let mut file = fs::File::create(&list)?;
        file.write_all(&unnamed.iter().flat_map(|dir| dir.as_os_str().as_bytes().iter().chain(&[0])).copied().collect::<Vec<u8>>())?;
        file.sync_all()?;
        sync_fs(disk)?;
        let _installing = lock_store(root)?;
        if present(root, digest) {
            let _ = fs::remove_dir_all(tmp);
            return Ok(());
        }
        if final_dir.exists() {
            // A copy without a marker was cut short and may hold empty files.
            // Moved aside rather than deleted here, which can take a while;
            // the next RetainLayers or CollectLayers clears it.
            move_aside(root, hex(digest)?)?;
        }
        fs::rename(tmp, final_dir)?;
        fs::rename(&list, marker(root, digest)?)?;
        fs::File::open(root)?.sync_all()
    })();
    let _ = fs::remove_file(&list);
    installed
}

/// The directories that the image `layers` (top first) makes shows with a
/// metadata of its own because a layer has files in them and no entry for
/// them, which Bazel and others leave out: each with the one of a layer below
/// that names it, as containerd gives it to them. A layer is unpacked once for
/// all images, so it can't have it itself. As there, a layer below counts
/// even where one between them hides its directory with an opaque parent.
pub fn unnamed_dirs(root: &Path, layers: &[&str]) -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut unnamed = Vec::with_capacity(layers.len());
    for digest in layers {
        let list = fs::read(marker(root, digest)?)?;
        unnamed.push(list.split(|b| *b == 0).filter(|dir| !dir.is_empty()).map(|dir| PathBuf::from(std::ffi::OsStr::from_bytes(dir))).collect::<BTreeSet<_>>());
    }
    let dirs: BTreeSet<&PathBuf> = unnamed.iter().flatten().collect();
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    let trees = layers.iter().map(|digest| inroot::open_root(&dir(root, digest)?)).collect::<io::Result<Vec<_>>>()?;
    let mut found = Vec::new();
    for path in dirs {
        let mut shown = false;
        for (tree, unnamed) in trees.iter().zip(&unnamed) {
            match inroot::open_dir(tree.as_fd(), path) {
                Ok(_) if unnamed.contains(path) => shown = true,
                Ok(named) => {
                    if shown {
                        found.push((path.clone(), fs::File::from(named).metadata()?));
                    }
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                // Something else hides what is below.
                Err(e) if e.kind() == io::ErrorKind::NotADirectory => break,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(found)
}

/// Renames the layer directory `hex` to a `.stale-` name of its own, which
/// [`delete_stale`] and [`retain`] delete.
fn move_aside(root: &Path, hex: &str) -> io::Result<()> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    fs::rename(root.join(hex), root.join(format!(".stale-{hex}-{nanos}")))
}

/// Holds the layer store for one install, or for [`set_aside`], until the
/// file drops.
fn lock_store(root: &Path) -> io::Result<fs::File> {
    lock_dir(root)
}

/// Holds the directory `dir` for one process until the file drops.
pub(super) fn lock_dir(dir: &Path) -> io::Result<fs::File> {
    let held = fs::File::open(dir)?;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&held);
    loop {
        // SAFETY: a valid descriptor that outlives the call.
        match sys::check(unsafe { libc::flock(fd, libc::LOCK_EX) } as _, "flock") {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            locked => return locked.map(|_| held),
        }
    }
}

/// Flushes the filesystem holding `file` to disk. Fails if anything on it
/// could not be written since `file` was opened.
fn sync_fs(file: &fs::File) -> io::Result<()> {
    // SAFETY: a valid descriptor that outlives the call.
    sys::check(unsafe { libc::syncfs(file.as_raw_fd()) } as _, "syncfs")?;
    Ok(())
}

/// Takes every layer not in `keep` (blob digests) out of the store while
/// containers run and other layers unpack: once it returns none of them is
/// [`present`], and [`delete_stale`] frees their files. The staging of an
/// unpack under way, and a layer in `keep` whatever its state, are left
/// alone; what a stopped agent left half-done is [`retain`]'s to clear.
pub fn set_aside<'a>(root: &Path, keep: impl Iterator<Item = &'a str>) -> io::Result<()> {
    let keep: std::collections::HashSet<&str> = keep.filter_map(|d| hex(d).ok()).collect();
    // An install checks for its layer and renames it in under this lock.
    let _no_install = lock_store(root)?;
    let mut unused = std::collections::BTreeSet::new();
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name();
        let Some(h) = name.to_str().map(|n| n.strip_suffix(".done").unwrap_or(n)) else { continue };
        if hex(h).is_ok_and(|h| !keep.contains(h)) {
            unused.insert(h.to_owned());
        }
    }
    for h in &unused {
        // The marker first: a layer without one is not used, so a stop
        // between the two leaves nothing that looks whole.
        for gone in [fs::remove_file(root.join(format!("{h}.done"))), move_aside(root, h)] {
            match gone {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Deletes what [`set_aside`] and installs moved aside.
pub fn delete_stale(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name().as_bytes().starts_with(b".stale-") {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Deletes every layer not in `keep` (blob digests), every layer without
/// its marker, and whatever an unpack left half-done. Anything that isn't
/// one of those names is left alone. Only for a store nothing uses yet: it
/// deletes unpacks under way too (see [`set_aside`]).
pub fn retain<'a>(root: &Path, keep: impl Iterator<Item = &'a str>) {
    let keep: std::collections::HashSet<&str> = keep.filter_map(|d| hex(d).ok()).collect();
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let leftover = name.starts_with(".tmp-") || name.starts_with(".stale-") || name.starts_with(".blob-");
        let (h, is_marker) = match name.strip_suffix(".done") {
            Some(h) => (h, true),
            None => (name, false),
        };
        let layer = h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
        if !leftover && !layer {
            continue;
        }
        let whole = layer && root.join(h).is_dir() && root.join(format!("{h}.done")).is_file();
        if leftover || !keep.contains(h) || !whole {
            let path = entry.path();
            let _ = if is_marker || !path.is_dir() { fs::remove_file(&path) } else { fs::remove_dir_all(&path) };
        }
    }
}

/// A reader that fails once more than `left` bytes have come through.
pub(super) struct Capped<R> {
    pub(super) inner: R,
    pub(super) left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > self.left {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "stream exceeds the allowed size"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Decoded tar in flight between a compressed layer's decoder and its
/// untar, in chunks: enough to keep both busy, and a bound on the memory
/// an install holds. The decoder waits while the queue is full, and fills
/// the chunks the untar has read again rather than new ones.
const DECODED_CHUNKS: usize = 4;
const DECODED_CHUNK: usize = 1 << 20;

/// Decompressing a layer and writing its files take about as long as each
/// other, so a compressed layer decodes on a thread of its own while this
/// one untars; the slower of the two alone sets the time.
fn unpack(blob: &mut (impl Read + Send), media_type: &str, dest: &Path, compressed: u64) -> io::Result<Unpacked> {
    let mut tar = decoded(blob, media_type, compressed)?;
    let mut dirs = Dirs::default();
    if !(media_type.ends_with("gzip") || media_type.ends_with("zstd")) {
        let bytes = untar_noting(tar, dest, &mut dirs)?;
        return Ok(Unpacked { bytes, unnamed: dirs.unnamed });
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<io::Result<Vec<u8>>>(DECODED_CHUNKS);
    let (read_tx, read_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(DECODED_CHUNKS);
    std::thread::scope(|s| {
        s.spawn(move || {
            loop {
                let mut chunk = read_rx.try_recv().unwrap_or_default();
                chunk.resize(DECODED_CHUNK, 0);
                let mut filled = 0;
                while filled < chunk.len() {
                    match tar.read(&mut chunk[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            // The untar may have ended, which is why nobody reads it.
                            let _ = tx.send(Err(e));
                            return;
                        }
                    }
                }
                chunk.truncate(filled);
                // An empty chunk is the end; a send that fails means the untar ended.
                if tx.send(Ok(chunk)).is_err() || filled == 0 {
                    return;
                }
            }
        });
        let bytes = untar_noting(Decoded { rx, read: read_tx, chunk: Vec::new(), at: 0, ended: false }, dest, &mut dirs)?;
        Ok(Unpacked { bytes, unnamed: dirs.unnamed })
    })
}

struct Unpacked {
    bytes: u64,
    unnamed: BTreeSet<PathBuf>,
}

/// Which directories a layer has files in, but no entry for.
#[derive(Default)]
struct Dirs {
    named: HashSet<PathBuf>,
    unnamed: BTreeSet<PathBuf>,
    /// The last entry's parent: most entries have the one before's.
    last: PathBuf,
}

impl Dirs {
    fn entry(&mut self, path: &Path, kind: tar::EntryType) {
        let path = in_layer(path);
        let parent = path.parent().unwrap_or(Path::new(""));
        if parent != self.last {
            for dir in parent.ancestors().take_while(|dir| !dir.as_os_str().is_empty()) {
                if self.named.contains(dir) || !self.unnamed.insert(dir.to_owned()) {
                    break;
                }
            }
            self.last = parent.to_owned();
        }
        // What is under a link is where that points.
        if kind.is_dir() || kind.is_symlink() {
            self.unnamed.remove(&path);
            self.named.insert(path);
        }
    }
}

/// The tar a layer's decoder thread hands over, chunk by chunk, ending at
/// its empty chunk; a decoder that stops without one is an error, never
/// the end of the tar.
struct Decoded {
    rx: std::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    read: std::sync::mpsc::SyncSender<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
    ended: bool,
}

impl Read for Decoded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.ended {
            return Ok(0);
        }
        while self.at == self.chunk.len() {
            match self.rx.recv() {
                Ok(Ok(chunk)) if chunk.is_empty() => {
                    self.ended = true;
                    return Ok(0);
                }
                Ok(Ok(chunk)) => {
                    // A full queue, or a decoder that ended, frees the chunk instead.
                    let _ = self.read.try_send(std::mem::replace(&mut self.chunk, chunk));
                    self.at = 0;
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(io::Error::other("the layer's decoder stopped")),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// The layer's tar stream, failing once it passes [`expansion_cap`].
fn decoded<'a>(blob: &'a mut (impl Read + Send), media_type: &str, compressed: u64) -> io::Result<Capped<Box<dyn Read + Send + 'a>>> {
    let buffered = BufReader::with_capacity(256 * 1024, blob);
    let inner: Box<dyn Read + Send + 'a> = if media_type.ends_with("gzip") {
        Box::new(flate2::read::MultiGzDecoder::new(buffered))
    } else if media_type.ends_with("zstd") {
        Box::new(ctrs_zstd::Decoder::new(buffered)?)
    } else {
        Box::new(buffered)
    };
    Ok(Capped { inner, left: expansion_cap(compressed) })
}

/// Unpacks a layer tarball, translating OCI whiteouts into the form overlayfs
/// reads: `.wh.name` becomes a 0:0 character device `name`, and
/// `.wh..wh..opq` marks its directory opaque.
#[cfg(test)]
fn untar(reader: impl Read, dest: &Path) -> io::Result<u64> {
    untar_noting(reader, dest, &mut Dirs::default())
}

fn untar_noting(reader: impl Read, dest: &Path, dirs: &mut Dirs) -> io::Result<u64> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_preserve_mtime(false);
    archive.set_overwrite(true);
    let mut total = 0u64;
    // A directory's times are set once everything in it is unpacked, which
    // would change them again.
    let mut times = Vec::new();
    // What this layer has deleted from those below and not made again.
    let mut deleted = HashSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        dirs.entry(&path, entry.header().entry_type());
        let name = path.file_name().map(|n| n.as_bytes()).unwrap_or_default();
        if let Some(hidden) = name.strip_prefix(b".wh.") {
            // `.wh.`, `.wh..` and `.wh...` would hide the directory itself or its parent.
            if matches!(hidden, b"" | b"." | b"..") {
                return Err(escapes());
            }
            let opaque = hidden == b".wh..opq";
            let gone = in_layer(&path).with_file_name(std::ffi::OsStr::from_bytes(hidden));
            if opaque {
                make_again(dest, &mut deleted, &gone, false)?;
            } else if gone.ancestors().any(|dir| deleted.contains(dir)) {
                // Its directory is deleted already.
                continue;
            }
            let parent = whiteout_dir(dest, path.parent().unwrap_or(Path::new("")))?;
            if opaque {
                mark_opaque(&parent)?;
            } else {
                let target = parent.join(std::ffi::OsStr::from_bytes(hidden));
                let _ = fs::remove_file(&target);
                let _ = fs::remove_dir_all(&target);
                sys::mknod(&sys::cstr(&target)?, libc::S_IFCHR, 0, 0)?;
                deleted.retain(|dir: &PathBuf| !dir.starts_with(&gone));
                deleted.insert(gone);
            }
            continue;
        }
        total += entry.size();
        let xattrs = pax_xattrs(&mut entry)?;
        // Entries whose paths escape the root (`..` components) come back
        // false and were skipped; a layer recorded as loaded with bytes
        // missing is a silent corruption, so refuse it.
        make_again(dest, &mut deleted, &in_layer(&path), entry.header().entry_type().is_dir())?;
        let (_dir, unpacked) = if entry.header().entry_type().is_hard_link() {
            let link = entry.link_name()?.unwrap_or_default().into_owned();
            let (dir, made) = hard_link(dest, &path, &link).map_err(|e| io::Error::new(e.kind(), format!("failed to link `{}` to `{}`: {e}", path.display(), link.display())))?;
            (Some(dir), made)
        } else if entry.unpack_in(dest)? {
            // Where `unpack_in` put it, after a check that the links on the
            // way there stay in the layer: `dest.join` of a name from `/`
            // would be that path on the engine host.
            (None, super::copy::checked_join(dest, &path)?)
        } else {
            return Err(escapes());
        };
        if is_node(entry.header().entry_type()) {
            if !node(&entry, &unpacked)? {
                continue;
            }
            super::copy::own(&unpacked, entry.header(), (id(entry.header().uid()?)?, id(entry.header().gid()?)?))?;
        }
        if !xattrs.is_empty() {
            for (key, value) in xattrs {
                set_pax_xattr(&unpacked, &key, &value);
            }
        }
        let kind = entry.header().entry_type();
        if let Ok(mtime) = mtime(&mut entry) {
            if kind.is_dir() {
                times.push((in_layer(&path), mtime));
            } else if !kind.is_hard_link() {
                set_times(&unpacked, mtime)?;
            }
        }
    }
    let root = inroot::open_root(dest)?;
    for (dir, mtime) in times {
        // An entry since can have put a link in a parent's place, or a file
        // in the directory's own.
        if let Ok(found) = inroot::open_dir(root.as_fd(), &dir) {
            set_times_at(&fd_path(&found), mtime, 0)?;
        }
    }
    Ok(total)
}

/// An owner id as Linux has them.
pub(super) fn id(v: u64) -> io::Result<libc::uid_t> {
    libc::uid_t::try_from(v).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("owner id {v} is too large")))
}

/// When an entry was modified, as Docker unpacks it: by the entry's PAX
/// record where it has one, as only that holds a part of a second or a time
/// past the header's field. A time Docker cannot represent, before 1970 or
/// after 2262, is read as zero.
pub(super) fn mtime<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<libc::timespec> {
    let record = entry.pax_extensions()?.and_then(|exts| exts.flatten().filter(|e| e.key_bytes() == b"mtime").last().and_then(|e| Some(e.value().ok()?.to_owned())));
    let (secs, nanos) = match record {
        Some(text) => {
            let (secs, part) = text.split_once('.').unwrap_or((&text, ""));
            let digits: String = part.chars().chain(std::iter::repeat('0')).take(9).collect();
            match (secs.parse::<i64>(), digits.parse()) {
                (Ok(_), Ok(_)) if text.starts_with('-') => (0, 0),
                (Ok(secs), Ok(nanos)) => (secs, nanos),
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid tar header")),
            }
        }
        None => (entry.header().mtime()? as i64, 0),
    };
    if !(0..=i64::MAX / 1_000_000_000).contains(&secs) {
        return Ok(libc::timespec { tv_sec: 0, tv_nsec: 0 });
    }
    Ok(libc::timespec { tv_sec: secs, tv_nsec: nanos })
}

/// Sets `path`'s access and modification times to `mtime`, a link's own
/// rather than its target's, as Docker unpacks an entry whose access time it
/// does not have. tar-rs alone sets no directory's times and makes a zero
/// time 1.
pub(super) fn set_times(path: &Path, mtime: libc::timespec) -> io::Result<()> {
    set_times_at(path, mtime, libc::AT_SYMLINK_NOFOLLOW)
}

fn set_times_at(path: &Path, mtime: libc::timespec, flags: libc::c_int) -> io::Result<()> {
    let c = sys::cstr(path)?;
    // SAFETY: a valid NUL-terminated path and an array of two timespecs.
    if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [mtime, mtime].as_ptr(), flags) } != 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("set times of {}: {e}", path.display())));
    }
    Ok(())
}

/// Whether an entry is a device or a named pipe.
pub(super) fn is_node(kind: tar::EntryType) -> bool {
    matches!(kind, tar::EntryType::Fifo | tar::EntryType::Char | tar::EntryType::Block)
}

/// Puts the device or named pipe an entry is at `target`, where tar-rs has
/// just unpacked it as an empty file. False where [`make_node`] made none.
pub(super) fn node<R: Read>(entry: &tar::Entry<'_, R>, target: &Path) -> io::Result<bool> {
    let header = entry.header();
    let kind = match header.entry_type() {
        tar::EntryType::Fifo => libc::S_IFIFO,
        tar::EntryType::Char => libc::S_IFCHR,
        _ => libc::S_IFBLK,
    };
    let device = if kind == libc::S_IFIFO { (0, 0) } else { (header.device_major()?.unwrap_or(0), header.device_minor()?.unwrap_or(0)) };
    fs::remove_file(target)?;
    make_node(target, kind, header.mode()? & 0o7777, device)
}

/// Makes a device, pipe or socket with exactly `mode`. False, and nothing
/// made, for a device where root may make none: in a user namespace, where
/// Docker leaves devices out too.
pub(super) fn make_node(path: &Path, kind: libc::mode_t, mode: u32, (major, minor): (u32, u32)) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    match sys::mknod(&sys::cstr(path)?, kind | 0o600, major, minor) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && matches!(kind, libc::S_IFCHR | libc::S_IFBLK) => return Ok(false),
        made => made?,
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(true)
}

/// The `SCHILY.xattr.*` pax keywords an entry carries, filtered to Linux
/// xattr namespaces. tar-rs applies these verbatim and fails the whole
/// entry on the first setxattr error, which rejects archives made by
/// macOS tooling (`com.apple.provenance` et al. have no Linux
/// namespace); filtering here keeps real xattrs (`user.*`, `security.*`,
/// `trusted.*`, `system.*`) working while foreign ones are skipped.
pub(crate) fn pax_xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    let Some(exts) = entry.pax_extensions()? else { return Ok(out) };
    for e in exts.flatten() {
        let Some(key) = e.key_bytes().strip_prefix(b"SCHILY.xattr.") else { continue };
        if key.starts_with(b"user.") || key.starts_with(b"trusted.") || key.starts_with(b"security.") || key.starts_with(b"system.") {
            out.push((key.to_vec(), e.value_bytes().to_vec()));
        }
    }
    Ok(out)
}

/// Best-effort `lsetxattr` for one pax keyword: a layer whose xattrs the
/// filesystem refuses still unpacks, matching how Docker treats xattr
/// application as non-fatal.
///
/// `lsetxattr` never follows a symlink at the last component, so a symlink
/// entry's xattrs can only label the link itself, never its target outside the
/// layer (DSLP-7). Linux refuses `user.*` on a symlink (EPERM); like Docker
/// (`pkg/archive`) and containerd, that error is ignored with the rest.
pub(crate) fn set_pax_xattr(path: &Path, key: &[u8], value: &[u8]) {
    let (Ok(p), Ok(k)) = (sys::cstr(path), std::ffi::CString::new(key)) else { return };
    // SAFETY: valid NUL-terminated path and name; value is an arbitrary
    // byte string with an explicit length.
    unsafe {
        libc::lsetxattr(p.as_ptr(), k.as_ptr(), value.as_ptr().cast(), value.len(), 0);
    }
}

/// An entry's path as it is unpacked: from the layer's root, whatever it
/// starts with.
fn in_layer(path: &Path) -> PathBuf {
    path.components().filter(|c| matches!(c, std::path::Component::Normal(_))).collect()
}

/// Lets a layer that deletes something make it again, as a layer's whiteouts
/// only hide what is in the layers below. If `path`, or a directory it is in,
/// is in `deleted`, its whiteout makes way: for an opaque directory if one is
/// to be there, as what was in it stays deleted.
fn make_again(dest: &Path, deleted: &mut HashSet<PathBuf>, path: &Path, is_dir: bool) -> io::Result<()> {
    if deleted.is_empty() {
        return Ok(());
    }
    let Some(gone) = path.ancestors().filter(|dir| deleted.contains(*dir)).last() else { return Ok(()) };
    deleted.remove(gone);
    // An entry since can have put a link in a parent's place.
    let root = inroot::open_root(dest)?;
    let Ok(parent) = inroot::open_dir(root.as_fd(), gone.parent().unwrap_or(Path::new(""))) else { return Ok(()) };
    let whiteout = fd_path(&parent).join(gone.file_name().unwrap_or_default());
    fs::remove_file(&whiteout)?;
    if is_dir || gone != path {
        fs::create_dir(&whiteout)?;
        mark_opaque(&whiteout)?;
    }
    Ok(())
}

fn mark_opaque(dir: &Path) -> io::Result<()> {
    let p = sys::cstr(dir)?;
    // SAFETY: valid NUL-terminated path, name and a 1-byte value.
    let ret = unsafe { libc::setxattr(p.as_ptr(), c"trusted.overlay.opaque".as_ptr(), b"y".as_ptr().cast(), 1, 0) };
    sys::check(ret as _, "mark opaque").map(drop)
}

/// A path the kernel resolves to exactly the directory `fd`.
fn fd_path(fd: &OwnedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// Makes the layer's `path` a hard link to its `link`, in place of what is
/// there. tar-rs takes a `link` from `/` for one on the engine host, and
/// follows one that is itself a symlink, which may point anywhere: both are
/// refused as outside the layer. Here `/` is the layer, and the symlink is
/// what gets linked. Returns where the link is, a path good as long as the
/// directory returned with it is open: `path` itself can lead through a
/// symlink of the layer to the engine host.
fn hard_link(dest: &Path, path: &Path, link: &Path) -> io::Result<(OwnedFd, PathBuf)> {
    // Refuses `..`, as for every entry.
    super::copy::checked_join(dest, path)?;
    let root = inroot::open_root(dest)?;
    let find = |path: &Path, parent: Last| {
        let name = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let dir = inroot::open(root.as_fd(), path.parent().unwrap_or(Path::new("")), parent)?.fd;
        let at = fd_path(&dir).join(name);
        Ok::<_, io::Error>((dir, at))
    };
    let (_from_dir, from) = find(link, Last::Exists)?;
    let (to_dir, to) = find(path, Last::Dir)?;
    match fs::hard_link(&from, &to) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        done => return done.map(|()| (to_dir, to)),
    }
    let (source, there) = (fs::symlink_metadata(&from)?, fs::symlink_metadata(&to)?);
    if (source.dev(), source.ino()) == (there.dev(), there.ino()) {
        return Ok((to_dir, to));
    }
    if there.is_dir() { fs::remove_dir_all(&to)? } else { fs::remove_file(&to)? }
    fs::hard_link(&from, &to)?;
    Ok((to_dir, to))
}

fn escapes() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "whiteout escapes the layer")
}

/// The directory under `dest` a whiteout lives in, made if missing. Every
/// step must be a real directory of this layer: an earlier entry could have
/// made one a symlink, which a check of the path's text cannot see and which
/// would carry the whiteout outside the layer.
fn whiteout_dir(dest: &Path, parent: &Path) -> io::Result<PathBuf> {
    let mut dir = dest.to_path_buf();
    for part in parent.components() {
        match part {
            std::path::Component::Normal(name) => dir.push(name),
            std::path::Component::CurDir => continue,
            _ => return Err(escapes()),
        }
        match fs::symlink_metadata(&dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(escapes()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&dir)?,
            Err(e) => return Err(e),
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A complete header: tar-rs refuses to unpack one with empty uid/gid.
    fn header(size: u64, mode: u32) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_size(size);
        h.set_mode(mode);
        // SAFETY: these getters have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        h.set_uid(u64::from(uid));
        h.set_gid(u64::from(gid));
        h.set_mtime(0);
        h.set_cksum();
        h
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ctrs-layers-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// One pax extended-header record (`"%d %s=%s\n"`, length includes
    /// itself, the space and the newline).
    fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
        let body = format!("{key}=");
        let mut len = body.len() + value.len() + 8;
        loop {
            let total = len.to_string().len() + 1 + body.len() + value.len() + 1;
            if total == len {
                break;
            }
            len = total;
        }
        let mut rec = format!("{len} {body}").into_bytes();
        rec.extend_from_slice(value);
        rec.push(b'\n');
        rec
    }

    /// bsdtar-style pax xattrs: `com.apple.*` names have no Linux
    /// namespace and must be skipped, not fail the unpack; `user.*` must
    /// still be applied.
    #[test]
    fn pax_xattrs_filtered_to_linux_namespaces() {
        let mut pax = pax_record("SCHILY.xattr.user.note", b"hello");
        pax.extend(pax_record("SCHILY.xattr.com.apple.provenance", b"junk"));
        let mut b = tar::Builder::new(Vec::new());
        let mut h = header(pax.len() as u64, 0o644);
        h.set_entry_type(tar::EntryType::XHeader);
        b.append_data(&mut h, "PaxHeader.0/f.txt", &pax[..]).unwrap();
        let mut h = header(1, 0o644);
        b.append_data(&mut h, "f.txt", &b"x"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        let dest = scratch("pax");
        untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).unwrap();
        assert_eq!(fs::read(dest.join("f.txt")).unwrap(), b"x");
        let p = sys::cstr(dest.join("f.txt")).unwrap();
        let mut buf = [0u8; 16];
        // SAFETY: valid path, buffer and length.
        let n = unsafe { libc::lgetxattr(p.as_ptr(), c"user.note".as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        assert_eq!(&buf[..n as usize], b"hello");
        let _ = fs::remove_dir_all(&dest);
    }

    fn xattr_of(path: &Path, name: &std::ffi::CStr) -> Option<Vec<u8>> {
        let p = sys::cstr(path).unwrap();
        let mut buf = [0u8; 64];
        // SAFETY: valid path, name, buffer and length.
        let n = unsafe { libc::lgetxattr(p.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        (n >= 0).then(|| buf[..n as usize].to_vec())
    }

    /// A pax xattr header followed by a symlink entry aimed outside the layer
    /// must not label the link's target (DSLP-7); a regular file's xattrs are
    /// still applied. `security.capability` is root-only, as in CI.
    #[test]
    fn symlink_entry_xattrs_do_not_follow_the_link() {
        // VFS_CAP_REVISION_2 blob granting CAP_SETUID.
        let mut cap = vec![1, 0, 0, 2, 0x80, 0, 0, 0];
        cap.resize(20, 0);
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        let base = scratch("xattr-outside");
        let dest = base.join(".tmp-layer");
        fs::create_dir_all(&dest).unwrap();
        let victim = base.join("victim");
        fs::write(&victim, b"host").unwrap();

        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, link: Option<&str>| {
            let mut pax = pax_record("SCHILY.xattr.user.deslop", b"pwned");
            if root {
                pax.extend(pax_record("SCHILY.xattr.security.capability", &cap));
            }
            let mut h = header(pax.len() as u64, 0o644);
            h.set_entry_type(tar::EntryType::XHeader);
            b.append_data(&mut h, format!("PaxHeader.0/{name}"), &pax[..]).unwrap();
            match link {
                Some(to) => {
                    let mut h = header(0, 0o777);
                    h.set_entry_type(tar::EntryType::Symlink);
                    b.append_link(&mut h, name, to).unwrap();
                }
                None => {
                    let mut h = header(1, 0o644);
                    b.append_data(&mut h, name, &b"x"[..]).unwrap();
                }
            }
        };
        add("abs", Some(victim.to_str().unwrap()));
        add("rel", Some("../victim"));
        add("plain", None);
        let bytes = b.into_inner().unwrap();
        untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).unwrap();

        assert_eq!(fs::read_link(dest.join("abs")).unwrap(), victim);
        assert_eq!(fs::read_link(dest.join("rel")).unwrap(), Path::new("../victim"));
        assert_eq!(xattr_of(&victim, c"user.deslop"), None, "user xattr followed the symlink");
        assert_eq!(xattr_of(&victim, c"security.capability"), None, "capability followed the symlink");
        // Behaviour kept: the regular file carries its records.
        assert_eq!(xattr_of(&dest.join("plain"), c"user.deslop").as_deref(), Some(&b"pwned"[..]));
        if root {
            assert_eq!(xattr_of(&dest.join("plain"), c"security.capability"), Some(cap));
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// Every directory of an image had the time of its unpacking, which
    /// fontconfig, for one, takes for fonts that changed; a pipe or device
    /// was an empty file.
    #[test]
    fn a_layer_keeps_its_times_and_its_pipes_and_devices() {
        use std::os::unix::fs::FileTypeExt;
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            assert!(std::env::var_os("CI").is_none(), "needs root to make a device");
            eprintln!("skipped: needs root to make a device");
            return;
        }
        let dest = scratch("times");
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, kind: tar::EntryType, mtime: u64, data: &[u8]| {
            let mut h = header(data.len() as u64, 0o750);
            h.set_entry_type(kind);
            h.set_mtime(mtime);
            if kind == tar::EntryType::Char {
                h.set_device_major(1).unwrap();
                h.set_device_minor(3).unwrap();
            }
            b.append_data(&mut h, name, data).unwrap();
        };
        add("pax_global_header", tar::EntryType::XGlobalHeader, 9, b"13 comment=x\n");
        add("d", tar::EntryType::Directory, 1000, b"");
        add("d/sub", tar::EntryType::Directory, 1100, b"");
        add("d/zero", tar::EntryType::Regular, 0, b"x");
        add("d/.wh.gone", tar::EntryType::Regular, 7, b"");
        add("d/pipe", tar::EntryType::Fifo, 1200, b"");
        add("d/null", tar::EntryType::Char, 1300, b"");
        add("d/sub/f", tar::EntryType::Regular, 1400, b"x");
        // One that became a link leads nowhere: not out of the layer either.
        add("l", tar::EntryType::Directory, 1500, b"");
        let mut h = header(0, 0o777);
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_link_name("/").unwrap();
        fs::write(dest.join("k"), "").unwrap();
        b.append_data(&mut h, "k", io::empty()).unwrap();
        let bytes = b.into_inner().unwrap();
        untar(&bytes[..], &dest).unwrap();
        let meta = |p: &str| fs::symlink_metadata(dest.join(p)).unwrap();
        for (name, mtime) in [("d", 1000), ("d/sub", 1100), ("d/zero", 0), ("d/pipe", 1200), ("d/null", 1300), ("d/sub/f", 1400), ("l", 1500)] {
            assert_eq!(meta(name).mtime(), mtime, "{name}");
        }
        assert!(meta("d/pipe").file_type().is_fifo() && meta("d/pipe").mode() & 0o7777 == 0o750);
        assert!(meta("d/null").file_type().is_char_device() && meta("d/null").rdev() == libc::makedev(1, 3));
        assert!(!dest.join("pax_global_header").exists());
        fs::remove_dir_all(&dest).unwrap();
    }

    /// A member named from `/` is unpacked under the layer, and its xattrs go
    /// to that file: not to the engine host's file of the same name, which on
    /// a Linux host an image could otherwise give a capability.
    #[test]
    fn xattrs_of_a_member_named_from_the_root_stay_in_the_layer() {
        let base = scratch("xattr-absolute");
        let dest = base.join(".tmp-layer");
        fs::create_dir_all(&dest).unwrap();
        let victim = base.join("victim");
        fs::write(&victim, b"host").unwrap();

        let mut b = tar::Builder::new(Vec::new());
        let pax = pax_record("SCHILY.xattr.user.note", b"image");
        let mut h = header(pax.len() as u64, 0o644);
        h.set_entry_type(tar::EntryType::XHeader);
        b.append_data(&mut h, "PaxHeader.0/victim", &pax[..]).unwrap();
        // The builder refuses an absolute name, so it goes into the header itself.
        let mut h = header(5, 0o644);
        let name = victim.as_os_str().as_bytes();
        assert!(name.len() <= 100, "the scratch path is too long for a tar name: {}", victim.display());
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_cksum();
        b.append(&h, &b"image"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).unwrap();

        let unpacked = dest.join(victim.strip_prefix("/").unwrap());
        assert_eq!(fs::read(&unpacked).unwrap(), b"image");
        assert_eq!(fs::read(&victim).unwrap(), b"host");
        assert_eq!(xattr_of(&victim, c"user.note"), None, "the xattr was set outside the layer");
        assert_eq!(xattr_of(&unpacked, c"user.note").as_deref(), Some(&b"image"[..]));
        let _ = fs::remove_dir_all(&base);
    }

    /// A layer whose first entry makes `foo` a symlink to `/` and whose
    /// second writes `foo/x` must not write outside the layer directory.
    #[test]
    fn symlink_parent_cannot_escape_layer() {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = header(0, 0o777);
        h.set_entry_type(tar::EntryType::Symlink);
        b.append_link(&mut h, "foo", "/").unwrap();
        let mut h = header(1, 0o644);
        b.append_data(&mut h, "foo/x", &b"x"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        let dest = scratch("escape");
        let err = untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).expect_err("writing through a symlinked parent must fail");
        // The refusal must be the path check, not some other unpack error.
        assert!(err.to_string().contains("outside"), "unexpected error: {err}");
        assert!(!Path::new("/x").is_file() || fs::read_to_string("/x").map_or(true, |c| c != "x"), "escaped to /x");
        let _ = fs::remove_dir_all(&dest);
    }

    fn whiteout_layer(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, link) in entries {
            if let Some(to) = link {
                let mut h = header(0, 0o777);
                h.set_entry_type(tar::EntryType::Symlink);
                b.append_link(&mut h, name, to).unwrap();
            } else {
                let mut h = header(0, 0o644);
                b.append_data(&mut h, name, &[][..]).unwrap();
            }
        }
        b.into_inner().unwrap()
    }

    /// A whiteout under a symlink to a directory outside the layer must not
    /// delete, replace or mark anything there.
    #[test]
    fn whiteout_through_symlink_stays_in_layer() {
        let outside = scratch("wh-outside");
        fs::write(outside.join("victim"), "keep").unwrap();
        let to = outside.to_str().unwrap();
        for hidden in ["foo/.wh.victim", "foo/.wh..wh..opq"] {
            let dest = scratch("wh-escape");
            let bytes = whiteout_layer(&[("foo", Some(to)), (hidden, None)]);
            let err = untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).expect_err(hidden);
            assert!(err.to_string().contains("escapes"), "{hidden}: unexpected error: {err}");
            assert_eq!(fs::read_to_string(outside.join("victim")).unwrap(), "keep", "{hidden}");
            assert!(!outside.join(&hidden[4..]).exists(), "{hidden}: placeholder written outside");
            let _ = fs::remove_dir_all(&dest);
        }
        let _ = fs::remove_dir_all(&outside);
    }

    /// Whiteouts naming the directory itself or its parent are refused
    /// before anything is removed.
    #[test]
    fn whiteout_of_dot_or_dotdot_is_refused() {
        for hidden in ["d/.wh.", "d/.wh..", "d/.wh..."] {
            let dest = scratch("wh-dots");
            fs::create_dir_all(dest.join("d")).unwrap();
            fs::write(dest.join("d/keep"), "x").unwrap();
            let bytes = whiteout_layer(&[(hidden, None)]);
            let err = untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).expect_err(hidden);
            assert!(err.to_string().contains("escapes"), "{hidden}: unexpected error: {err}");
            assert!(dest.join("d/keep").is_file(), "{hidden}");
            let _ = fs::remove_dir_all(&dest);
        }
    }

    /// A whiteout whose own path is absolute (the tar builder won't write
    /// one, so the header is patched by hand) must not reach outside.
    #[test]
    fn whiteout_path_cannot_escape_layer() {
        let base = scratch("wh-abs");
        let dest = base.join("layer");
        fs::create_dir(&dest).unwrap();
        fs::write(base.join("keep"), "x").unwrap();
        let path = format!("{}/.wh.keep", base.display());
        let mut b = tar::Builder::new(Vec::new());
        b.append_data(&mut header(0, 0o644), "a".repeat(path.len()), &[][..]).unwrap();
        let mut bytes = b.into_inner().unwrap();
        bytes[..100].fill(0);
        bytes[..path.len()].copy_from_slice(path.as_bytes());
        bytes[148..156].fill(b' ');
        let checksum: u32 = bytes[..512].iter().map(|b| u32::from(*b)).sum();
        bytes[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        assert!(untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).is_err());
        assert!(base.join("keep").is_file());
        let _ = fs::remove_dir_all(&base);
    }

    /// An ordinary whiteout becomes overlayfs's 0:0 character device and
    /// leaves no `.wh.` file behind. mknod needs root, as in the guest.
    #[test]
    fn whiteout_becomes_char_device() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for mknod");
            return;
        }
        let probe = scratch("wh-probe");
        fs::create_dir_all(&probe).unwrap();
        let probe_path = probe.join("dev");
        // SAFETY: plain C library call.
        match sys::cstr(&probe_path).and_then(|p| sys::mknod(&p, libc::S_IFCHR, 0, 0)) {
            Ok(()) => {
                let _ = fs::remove_file(&probe_path);
            }
            Err(_) => {
                eprintln!("skipped: this environment forbids mknod of device 0:0");
                let _ = fs::remove_dir_all(&probe);
                return;
            }
        }
        let _ = fs::remove_dir_all(&probe);
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let dest = scratch("wh-ok");
        fs::create_dir_all(dest.join("etc")).unwrap();
        fs::write(dest.join("etc/gone"), "x").unwrap();
        let bytes = whiteout_layer(&[("etc/.wh.gone", None)]);
        untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).unwrap();
        let m = fs::symlink_metadata(dest.join("etc/gone")).unwrap();
        assert!(m.file_type().is_char_device() && m.rdev() == 0, "not a 0:0 char device");
        assert!(!dest.join("etc/.wh.gone").exists(), "placeholder left behind");
        let _ = fs::remove_dir_all(&dest);
        // As `docker commit` writes them: no owner or time, which tar-rs
        // would refuse to unpack. A whiteout is never unpacked, so it works,
        // and missing parents are made.
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(0);
        h.set_mode(0o644);
        b.append_data(&mut h, "usr/share/.wh.doc", std::io::empty()).unwrap();
        let bytes = b.into_inner().unwrap();
        let dest = scratch("wh-bare");
        untar(Capped { inner: &bytes[..], left: u64::MAX }, &dest).unwrap();
        assert!(fs::symlink_metadata(dest.join("usr/share/doc")).unwrap().file_type().is_char_device());
        let _ = fs::remove_dir_all(&dest);
    }

    fn layer_blob(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, data) in files {
            b.append_data(&mut header(data.len() as u64, 0o644), name, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    const D1: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const D2: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn gzip_layers_restore_contents_and_empty_archives() {
        let root = scratch("gzip");
        for (digest, files) in [(D1, vec![("file", &b"contents"[..])]), (D2, vec![])] {
            let blob = gzip(&layer_blob(&files));
            let begin = LayerBegin { digest, media_type: "application/vnd.oci.image.layer.v1.tar+gzip", size: blob.len() as u64 };
            receive(&mut &blob[..], &begin, &root).unwrap();
            assert!(present(&root, digest));
        }
        assert_eq!(fs::read(dir(&root, D1).unwrap().join("file")).unwrap(), b"contents");
        assert_eq!(fs::read_dir(dir(&root, D2).unwrap()).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concatenated_gzip_members_form_one_layer() {
        let root = scratch("gzip-members");
        let tar = layer_blob(&[("file", b"contents")]);
        let split = tar.len() / 2;
        let mut blob = gzip(&tar[..split]);
        blob.extend(gzip(&tar[split..]));
        let begin = LayerBegin { digest: D1, media_type: "application/vnd.oci.image.layer.v1.tar+gzip", size: blob.len() as u64 };
        receive(&mut &blob[..], &begin, &root).unwrap();
        assert_eq!(fs::read(dir(&root, D1).unwrap().join("file")).unwrap(), b"contents");
        fs::remove_dir_all(root).unwrap();
    }

    /// A streamed layer is installed only after the host's commit byte, and
    /// a stream that ends without it, or cut short, leaves nothing behind.
    #[test]
    fn a_streamed_layer_installs_only_once_the_host_commits_it() {
        let root = scratch("stream");
        let blob = gzip(&layer_blob(&[("file", b"contents")]));
        let begin = |digest| LayerBegin { digest, media_type: "application/vnd.oci.image.layer.v1.tar+gzip", size: blob.len() as u64 };
        let committed = [&blob[..], &[ctrs_proto::LAYER_COMMIT]].concat();
        receive_stream(&mut &committed[..], &begin(D1), &root).unwrap();
        assert!(present(&root, D1));
        assert_eq!(fs::read(dir(&root, D1).unwrap().join("file")).unwrap(), b"contents");
        for unconfirmed in [blob.clone(), [&blob[..], &[0]].concat(), blob[..blob.len() - 1].to_vec()] {
            assert!(receive_stream(&mut &unconfirmed[..], &begin(D2), &root).is_err());
            assert!(!present(&root, D2));
        }
        let names: Vec<_> = fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(names.iter().all(|n| !n.starts_with(".tmp-")), "no staging left: {names:?}");
        fs::remove_dir_all(root).unwrap();
    }

    /// Installs of one layer can run in two processes at once (a streamed
    /// layer and an install child, for two pulls sharing it): each waits
    /// for the store's lock to check for the layer and rename its own in,
    /// so neither moves the other's whole layer aside.
    #[test]
    fn an_install_waits_for_the_store_lock() {
        let root = scratch("stream-lock");
        let blob = gzip(&layer_blob(&[("file", b"contents")]));
        let begin = LayerBegin { digest: D1, media_type: "application/vnd.oci.image.layer.v1.tar+gzip", size: blob.len() as u64 };
        let committed = [&blob[..], &[ctrs_proto::LAYER_COMMIT]].concat();
        let held = lock_store(&root).unwrap();
        std::thread::scope(|s| {
            let streamed = s.spawn(|| receive_stream(&mut &committed[..], &begin, &root));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!present(&root, D1), "installed while another install held the store");
            drop(held);
            streamed.join().unwrap().unwrap();
        });
        assert!(present(&root, D1));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn truncated_gzip_never_commits_a_layer() {
        let root = scratch("gzip-truncated");
        let mut blob = gzip(&layer_blob(&[("file", &vec![b'x'; 512 * 1024])]));
        blob.truncate(blob.len() / 2);
        let begin = LayerBegin { digest: D1, media_type: "application/vnd.oci.image.layer.v1.tar+gzip", size: blob.len() as u64 };
        assert!(receive(&mut &blob[..], &begin, &root).is_err());
        assert!(!present(&root, D1));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// A blob on the share is the host's store file: an install reads it
    /// where it is and leaves it, and one shorter than the size the host
    /// named installs nothing.
    #[test]
    fn shared_blobs_stay_and_a_short_one_installs_nothing() {
        let root = scratch("shared");
        let store = scratch("shared-store");
        let blob = gzip(&layer_blob(&[("file", b"contents")]));
        let path = store.join("blob");
        fs::write(&path, &blob).unwrap();
        let job = |digest: &str, size: u64| InstallJob {
            seq: 0,
            digest: digest.to_owned(),
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_owned(),
            size,
            blob: Blob::Shared(path.clone()),
            started: Instant::now(),
        };
        assert!(finish_job(&root, &job(D2, blob.len() as u64 + 1)).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        finish_job(&root, &job(D1, blob.len() as u64)).unwrap();
        assert_eq!(fs::read(dir(&root, D1).unwrap().join("file")).unwrap(), b"contents");
        assert_eq!(fs::read(&path).unwrap(), blob);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(store).unwrap();
    }

    fn send(root: &Path, digest: &str, blob: &[u8]) -> LayerStored {
        let begin = LayerBegin { digest, media_type: "application/vnd.oci.image.layer.v1.tar", size: blob.len() as u64 };
        receive(&mut &blob[..], &begin, root).unwrap()
    }

    /// A stored layer is present only with its marker; one cut short
    /// (directory, no marker) is not, and is replaced when sent again.
    #[test]
    fn layer_without_marker_is_replaced() {
        let root = scratch("marker");
        let blob = layer_blob(&[("bin/sh", b"real")]);
        send(&root, D1, &blob);
        assert!(present(&root, D1));
        assert_eq!(fs::read(dir(&root, D1).unwrap().join("bin/sh")).unwrap(), b"real");

        // What a VM stopped before the flush leaves: names, empty contents.
        fs::remove_file(marker(&root, D1).unwrap()).unwrap();
        fs::write(dir(&root, D1).unwrap().join("bin/sh"), b"").unwrap();
        assert!(!present(&root, D1));
        send(&root, D1, &blob);
        assert!(present(&root, D1));
        assert_eq!(fs::read(dir(&root, D1).unwrap().join("bin/sh")).unwrap(), b"real");
        let _ = fs::remove_dir_all(&root);
    }

    /// Retain keeps whole layers it is told to and deletes the rest:
    /// unlisted layers, unmarked ones, leftovers. Other names stay.
    #[test]
    fn retain_deletes_unused_and_broken_layers() {
        let root = scratch("retain");
        let blob = layer_blob(&[("f", b"x")]);
        send(&root, D1, &blob);
        send(&root, D2, &blob);
        let broken = "3".repeat(64);
        fs::create_dir(root.join(&broken)).unwrap();
        fs::create_dir(root.join(format!(".stale-{broken}-1"))).unwrap();
        fs::create_dir(root.join(format!(".tmp-{broken}"))).unwrap();
        fs::write(root.join("other"), "keep").unwrap();

        retain(&root, [D1, &format!("sha256:{broken}")].into_iter());
        assert!(present(&root, D1));
        assert!(!dir(&root, D2).unwrap().exists() && !marker(&root, D2).unwrap().exists());
        assert!(!root.join(&broken).exists(), "unmarked layer kept");
        assert!(!root.join(format!(".stale-{broken}-1")).exists() && !root.join(format!(".tmp-{broken}")).exists());
        assert!(root.join("other").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    /// CTRS-262: a collection while the agent works takes unlisted layers out
    /// of the store at once and their files after, and leaves the staging of
    /// unpacks under way, so those still install.
    #[test]
    fn a_live_collection_spares_kept_layers_and_unpacks_under_way() {
        let root = scratch("set-aside");
        let blob = layer_blob(&[("f", b"x")]);
        send(&root, D1, &blob);
        send(&root, D2, &blob);
        let unpacking = "3".repeat(64);
        for staging in [format!(".tmp-{unpacking}"), format!(".tmp-{unpacking}-42"), "other".into()] {
            fs::create_dir(root.join(staging)).unwrap();
        }
        fs::write(root.join(format!(".blob-7-{unpacking}")), "blob").unwrap();
        let orphan = "4".repeat(64);
        fs::write(root.join(format!("{orphan}.done")), "").unwrap();
        let names = || {
            let mut names: Vec<_> = fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };

        set_aside(&root, [D1].into_iter()).unwrap();
        assert!(present(&root, D1));
        assert!(!present(&root, D2) && !dir(&root, D2).unwrap().exists());
        assert_eq!(names().iter().filter(|n| n.starts_with(".stale-")).count(), 1, "its files wait to be deleted");
        // Sent again before they are, it is a new layer.
        send(&root, D2, &blob);
        delete_stale(&root).unwrap();
        assert!(present(&root, D1) && present(&root, D2));

        set_aside(&root, [D1].into_iter()).unwrap();
        delete_stale(&root).unwrap();
        let mut left = vec![format!(".blob-7-{unpacking}"), format!(".tmp-{unpacking}"), format!(".tmp-{unpacking}-42"), D1[7..].to_owned(), format!("{}.done", &D1[7..]), "other".to_owned()];
        left.sort();
        assert_eq!(names(), left);
        fs::remove_dir_all(&root).unwrap();
    }

    /// An install that is about to find its layer in the store, or rename it
    /// in, holds off a collection, so neither sees half of the other.
    #[test]
    fn a_live_collection_waits_for_the_store_lock() {
        let root = scratch("set-aside-lock");
        send(&root, D1, &layer_blob(&[("f", b"x")]));
        let installing = lock_store(&root).unwrap();
        std::thread::scope(|s| {
            let collecting = s.spawn(|| set_aside(&root, std::iter::empty()));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(present(&root, D1), "collected while an install held the store");
            drop(installing);
            collecting.join().unwrap().unwrap();
        });
        assert!(!present(&root, D1));
        fs::remove_dir_all(&root).unwrap();
    }

    /// A layer that expands past its cap is refused.
    #[test]
    fn expansion_is_capped() {
        let mut b = tar::Builder::new(Vec::new());
        let data = vec![0u8; 4096];
        let mut h = header(data.len() as u64, 0o644);
        b.append_data(&mut h, "big", &data[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        // As in receive(): a layer that fails is discarded, never reused.
        let capped = scratch("cap");
        assert!(untar(Capped { inner: &bytes[..], left: 1024 }, &capped).is_err());
        let _ = fs::remove_dir_all(&capped);
        let fresh = scratch("cap-ok");
        assert_eq!(untar(Capped { inner: &bytes[..], left: u64::MAX }, &fresh).unwrap(), 4096);
        let _ = fs::remove_dir_all(&fresh);
        assert_eq!(expansion_cap(1), 1 << 30);
        assert_eq!(expansion_cap(1 << 40), 64 << 30);
    }

    const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
    const ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

    #[test]
    fn zstd_layer_skips_leading_metadata_frames() {
        let plain = b"image layer contents";
        let mut blob = vec![0x50, 0x2a, 0x4d, 0x18, 1, 0, 0, 0, b'X', 0x5f, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];
        blob.extend(ruzstd::encoding::compress_to_vec(&plain[..], ruzstd::encoding::CompressionLevel::Uncompressed));
        let mut actual = Vec::new();
        decoded(&mut &blob[..], ZSTD, blob.len() as u64).unwrap().read_to_end(&mut actual).unwrap();
        assert_eq!(actual, plain);
    }

    const BLOCK: usize = 64 << 10;
    const BLOCKS: u64 = 32768;

    /// A deterministic equivalent of the W6 compatibility fixture, rebuilt
    /// from its documented construction because the original artifacts were
    /// deleted: one 64 KiB high-entropy block repeated 32,768 times (2 GiB)
    /// as the single file of a layer tarball.
    fn repeated_block() -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        (0..BLOCK)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn payload_header() -> tar::Header {
        let mut h = header(BLOCKS * BLOCK as u64, 0o644);
        h.set_path("payload").unwrap();
        h.set_cksum();
        h
    }

    /// The layer tarball, streamed: header, payload, end-of-archive blocks.
    struct RepeatedLayer {
        head: Vec<u8>,
        block: Vec<u8>,
        offset: u64,
    }

    impl RepeatedLayer {
        fn new() -> Self {
            Self { head: payload_header().as_bytes().to_vec(), block: repeated_block(), offset: 0 }
        }
        fn len() -> u64 {
            512 + BLOCKS * BLOCK as u64 + 1024
        }
    }

    impl Read for RepeatedLayer {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let payload_end = 512 + BLOCKS * BLOCK as u64;
            let n = if self.offset < 512 {
                let at = self.offset as usize;
                let n = buf.len().min(512 - at);
                buf[..n].copy_from_slice(&self.head[at..at + n]);
                n
            } else if self.offset < payload_end {
                let at = ((self.offset - 512) % BLOCK as u64) as usize;
                let n = buf.len().min(BLOCK - at).min((payload_end - self.offset) as usize);
                buf[..n].copy_from_slice(&self.block[at..at + n]);
                n
            } else {
                let n = buf.len().min((Self::len() - self.offset) as usize);
                buf[..n].fill(0);
                n
            };
            self.offset += n as u64;
            Ok(n)
        }
    }

    /// The same layer as one zstd frame: a raw block holding the tar header
    /// and the first payload block, then blocks that each copy the previous
    /// 64 KiB, as a long-window zstd encoder (BuildKit's level 3) emits.
    fn repeated_layer_zstd() -> Vec<u8> {
        fn block_header(out: &mut Vec<u8>, kind: u32, size: u32, last: bool) {
            out.extend_from_slice(&((size << 3) | (kind << 1) | u32::from(last)).to_le_bytes()[..3]);
        }
        fn copy_previous_block(out: &mut Vec<u8>, length: u32) {
            let (ml_code, ml_bits, ml_base) = if length > 65538 { (52u8, 16, 65539) } else { (51u8, 15, 32771) };
            let of_extra = 3u64;
            let bits = (u64::from(length - ml_base)) | (of_extra << ml_bits) | (1 << (ml_bits + 16));
            let stream = &bits.to_le_bytes()[..(ml_bits as usize + 16) / 8 + 1];
            let body = [&[0x00, 0x01, 0x54, 0x00, 16, ml_code][..], stream].concat();
            block_header(out, 2, body.len() as u32, false);
            out.extend_from_slice(&body);
        }
        let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38];
        let first = [payload_header().as_bytes(), &repeated_block()[..]].concat();
        block_header(&mut out, 0, first.len() as u32, false);
        out.extend_from_slice(&first);
        for _ in 0..(BLOCKS - 1) / 2 {
            copy_previous_block(&mut out, 2 * BLOCK as u32);
        }
        copy_previous_block(&mut out, BLOCK as u32);
        block_header(&mut out, 1, 1024, true);
        out.push(0);
        out
    }

    fn same_bytes(mut got: impl Read, mut want: impl Read) -> io::Result<u64> {
        let (mut a, mut b) = (vec![0; 1 << 20], vec![0; 1 << 20]);
        let mut total = 0;
        loop {
            let n = got.read(&mut a)?;
            want.read_exact(&mut b[..n])?;
            assert!(a[..n] == b[..n], "decoded layer differs at byte {total}");
            if n == 0 {
                assert_eq!(want.read(&mut b)?, 0, "decoded layer ends early at byte {total}");
                return Ok(total);
            }
            total += n as u64;
        }
    }

    /// The compressed size that made a zstd default reject a valid layer:
    /// the frame decodes to the exact tarball, but its 256x expansion
    /// allowance is the 1 GiB floor, below the 2 GiB payload.
    #[test]
    fn highly_compressible_zstd_layer_exceeds_the_expansion_cap() {
        let blob = repeated_layer_zstd();
        assert!(expansion_cap(blob.len() as u64) < RepeatedLayer::len());
        let decoder = ruzstd::decoding::StreamingDecoder::new(&blob[..]).unwrap();
        assert_eq!(same_bytes(decoder, RepeatedLayer::new()).unwrap(), RepeatedLayer::len());

        let err = same_bytes(decoded(&mut &blob[..], ZSTD, blob.len() as u64).unwrap(), RepeatedLayer::new()).unwrap_err();
        assert_eq!(err.to_string(), "stream exceeds the allowed size");
    }

    #[test]
    fn rejected_zstd_layer_leaves_no_partial_layer() {
        let root = scratch("zstd-cap");
        let blob = repeated_layer_zstd();
        let begin = LayerBegin { digest: D1, media_type: ZSTD, size: blob.len() as u64 };
        let err = receive(&mut &blob[..], &begin, &root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(format!("{err:?}").contains("stream exceeds the allowed size"), "{err:?}");
        assert!(!present(&root, D1));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// Deflate's 32 KiB window cannot reach a 64 KiB repeat, so a gzip layer
    /// of this payload stays about its own size (BuildKit's default gzip
    /// layer was 2,148,142,839 bytes) and keeps the 64 GiB allowance. Stored
    /// deflate blocks stand in for that encoder here.
    #[test]
    fn same_layer_as_gzip_decodes_exactly_within_the_cap() {
        let mut encoder = flate2::read::GzEncoder::new(RepeatedLayer::new(), flate2::Compression::none());
        let gzip_len = io::copy(&mut encoder, &mut io::sink()).unwrap();
        assert!(expansion_cap(gzip_len) > RepeatedLayer::len());
        let mut blob = flate2::read::GzEncoder::new(RepeatedLayer::new(), flate2::Compression::none());
        assert_eq!(same_bytes(decoded(&mut blob, GZIP, gzip_len).unwrap(), RepeatedLayer::new()).unwrap(), RepeatedLayer::len());
    }

    /// Podman's zstd:chunked starts a frame with each file: a layer had its
    /// first file alone, and nothing said that the others were missing.
    #[test]
    fn every_frame_of_a_zstd_layer_is_unpacked() {
        let root = scratch("zstd-frames");
        let names = ["one", "two", "three"];
        let blob: Vec<u8> = names
            .iter()
            .map(|name| {
                let mut h = tar::Header::new_gnu();
                h.set_size(name.len() as u64);
                h.set_mode(0o644);
                h.set_uid(0);
                h.set_gid(0);
                h.set_mtime(0);
                let mut b = tar::Builder::new(Vec::new());
                b.append_data(&mut h, name, name.as_bytes()).unwrap();
                b.get_ref().clone()
            })
            .chain([vec![0; 1024]])
            .flat_map(|part| ruzstd::encoding::compress_to_vec(&part[..], ruzstd::encoding::CompressionLevel::Fastest))
            .collect();
        receive(&mut &blob[..], &LayerBegin { digest: D1, media_type: ZSTD, size: blob.len() as u64 }, &root).unwrap();
        for name in names {
            assert_eq!(fs::read_to_string(dir(&root, D1).unwrap().join(name)).ok().as_deref(), Some(name));
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// A marker that is there says its layer is whole, list and all. Needs
    /// root for a filesystem to fill.
    #[test]
    fn a_layer_whose_list_is_not_written_is_not_present() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for a tmpfs");
            return;
        }
        let root = scratch("full");
        sys::mount(c"tmpfs", &sys::cstr(&root).unwrap(), c"tmpfs", 0, Some(c"size=256k")).unwrap();
        let unnamed = BTreeSet::from([PathBuf::from("home/user"), PathBuf::from("tmp")]);
        let tmp = root.join(".tmp-layer");
        let place = |digest: &str| {
            fs::create_dir_all(&tmp).unwrap();
            install(&root, digest, &tmp, &fs::File::open(&tmp).unwrap(), &dir(&root, digest).unwrap(), &unnamed)
        };
        fs::write(root.join("filler"), vec![1; 512 << 10]).unwrap_err();
        let full = place(D1);
        let present_full = present(&root, D1);
        fs::remove_file(root.join("filler")).unwrap();
        // Something in the marker's place that a file can't replace.
        fs::create_dir(marker(&root, D2).unwrap()).unwrap();
        let blocked = place(D2);
        let present_blocked = present(&root, D2);
        let again = place(D1);
        let (present_again, list) = (present(&root, D1), fs::read(marker(&root, D1).unwrap()));
        let staged = fs::read_dir(&root).unwrap().filter(|e| e.as_ref().unwrap().file_name().as_bytes().ends_with(b"layer.done")).count();
        sys::umount(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(full.unwrap_err().kind(), io::ErrorKind::StorageFull);
        assert!(!present_full, "a full disk");
        assert!(blocked.is_err() && !present_blocked, "a marker that can't be renamed in");
        again.unwrap();
        assert!(present_again);
        assert_eq!(list.unwrap(), b"home/user\0tmp\0");
        assert_eq!(staged, 0);
    }

    /// An archive of empty entries: a name, its kind, and what it links to.
    fn entries(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for &(name, kind, link) in entries {
            let mut h = header(0, 0o755);
            h.set_entry_type(kind);
            if link.is_empty() { b.append_data(&mut h, name, &[][..]).unwrap() } else { b.append_link(&mut h, name, link).unwrap() }
        }
        b.into_inner().unwrap()
    }

    /// A hard link names a path in the layer, whatever it starts with, and
    /// that may be a symlink to nothing or to outside it. One replaces what
    /// an earlier entry made.
    #[test]
    fn a_hard_link_names_what_is_in_its_layer() {
        use tar::EntryType::{Link, Regular, Symlink};
        let base = scratch("hard-links");
        let dest = base.join("layer");
        fs::create_dir(&dest).unwrap();
        fs::write(base.join("host"), "x").unwrap();
        let host = base.join("host").display().to_string();
        let bytes = entries(&[
            ("bin/a", Regular, ""),
            ("bin/b", Link, "/bin/a"),
            ("new/dir/c", Link, "./bin/a"),
            ("bin/c", Regular, ""),
            ("bin/c", Link, "bin/a"),
            ("bin/c", Link, "bin/a"),
            ("bin/d", Symlink, &host),
            ("bin/e", Link, "bin/d"),
            ("sbin", Symlink, "/bin"),
            ("bin/f", Link, "sbin/a"),
        ]);
        untar(&bytes[..], &dest).unwrap();
        let inode = |name: &str| fs::symlink_metadata(dest.join(name)).unwrap().ino();
        for link in ["bin/b", "new/dir/c", "bin/c", "bin/f"] {
            assert_eq!(inode(link), inode("bin/a"), "{link}");
        }
        assert_eq!(inode("bin/e"), inode("bin/d"));
        assert_eq!(fs::read_link(dest.join("bin/e")).unwrap(), Path::new(&host));

        // Not a file of the host's, nor one that is only in a layer below.
        let err = untar(&entries(&[("stolen", Link, &host)])[..], &dest).unwrap_err();
        assert!(err.kind() == io::ErrorKind::NotFound && err.to_string().contains(&format!("failed to link `stolen` to `{host}`")), "{err}");
        assert!(!dest.join("stolen").exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// The attributes of a hard link go where the link went: a symlink of the
    /// layer on the way there is one within the layer, not the host's.
    #[test]
    fn a_hard_links_xattrs_stay_in_the_layer() {
        use tar::EntryType::{Link, Regular, Symlink};
        let base = scratch("hard-link-xattrs");
        let (dest, host) = (base.join("layer"), base.join("host"));
        fs::create_dir(&dest).unwrap();
        fs::create_dir(&host).unwrap();
        fs::write(host.join("x"), "host").unwrap();
        // So that the name resolves on the host too, whichever way it goes.
        let in_layer = dest.join(host.strip_prefix("/").unwrap());
        let mut b = tar::Builder::new(Vec::new());
        for (name, kind, link) in [("a", Regular, ""), ("d", Symlink, host.to_str().unwrap()), ("d/x", Link, "a")] {
            let mut h = header(0, 0o644);
            h.set_entry_type(kind);
            if kind == Link {
                b.append_pax_extensions([("SCHILY.xattr.user.note", &b"image"[..])]).unwrap();
            }
            if link.is_empty() { b.append_data(&mut h, name, &[][..]).unwrap() } else { b.append_link(&mut h, name, link).unwrap() }
        }
        untar(&b.into_inner().unwrap()[..], &dest).unwrap();
        assert_eq!(xattr_of(&host.join("x"), c"user.note"), None, "the xattr was set outside the layer");
        assert_eq!(fs::read(host.join("x")).unwrap(), b"host");
        assert_eq!(xattr_of(&in_layer.join("x"), c"user.note").as_deref(), Some(&b"image"[..]));
        assert_eq!(fs::metadata(in_layer.join("x")).unwrap().ino(), fs::metadata(dest.join("a")).unwrap().ino());

        // A file is not written through such a link, as before.
        let err = untar(&entries(&[("d/y", Regular, "")])[..], &dest).unwrap_err();
        assert!(err.to_string().contains("outside") && !host.join("y").exists() && !in_layer.join("y").exists(), "{err}");
        let _ = fs::remove_dir_all(&base);
    }

    /// A layer's whiteout hides only what is in the layers below: what the
    /// layer has there itself stays, and what was in a directory is still
    /// deleted. Needs root for whiteouts.
    #[test]
    fn a_layer_makes_again_what_it_deletes() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for mknod");
            return;
        }
        use tar::EntryType::{Directory, Link, Regular, Symlink};
        let dest = scratch("made-again");
        let bytes = entries(&[
            (".wh.dir", Regular, ""),
            ("dir", Directory, ""),
            ("dir/new", Regular, ""),
            ("a/.wh.b", Regular, ""),
            ("a/b/c/new", Regular, ""),
            ("outer/.wh.inner", Regular, ""),
            (".wh.outer", Regular, ""),
            ("outer/inner/new", Regular, ""),
            (".wh.empty", Regular, ""),
            ("empty/.wh..wh..opq", Regular, ""),
            (".wh.file", Regular, ""),
            ("file", Regular, ""),
            (".wh.link", Regular, ""),
            ("link", Symlink, "dir"),
            (".wh.hard", Regular, ""),
            ("hard", Link, "file"),
            (".wh.gone", Regular, ""),
            ("gone/.wh.more", Regular, ""),
        ]);
        untar(&bytes[..], &dest).unwrap();
        let kind = |name: &str| {
            let m = fs::symlink_metadata(dest.join(name)).unwrap();
            let opaque = xattr_of(&dest.join(name), c"trusted.overlay.opaque").is_some();
            (m.is_dir(), m.is_file(), m.is_symlink(), opaque)
        };
        for name in ["dir", "a/b", "outer", "empty"] {
            assert_eq!(kind(name), (true, false, false, true), "{name}");
        }
        for name in ["a", "outer/inner"] {
            assert_eq!(kind(name), (true, false, false, false), "{name}");
        }
        for name in ["dir/new", "a/b/c/new", "outer/inner/new", "file", "hard"] {
            assert_eq!(kind(name), (false, true, false, false), "{name}");
        }
        assert_eq!(kind("link"), (false, false, true, false));
        assert_eq!(fs::symlink_metadata(dest.join("gone")).unwrap().rdev(), 0);
        assert_eq!(kind("gone"), (false, false, false, false));
        let _ = fs::remove_dir_all(&dest);
    }

    /// A whiteout whose parent has become a link is not looked for through it.
    #[test]
    fn making_something_again_stays_in_the_layer() {
        let base = scratch("made-again-outside");
        let dest = base.join("layer");
        fs::create_dir(&dest).unwrap();
        fs::write(base.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&base, dest.join("dir")).unwrap();
        let mut deleted = HashSet::from([PathBuf::from("dir/keep")]);
        make_again(&dest, &mut deleted, Path::new("dir/keep"), false).unwrap();
        assert!(base.join("keep").is_file());
        let _ = fs::remove_dir_all(&base);
    }

    /// The host's next request follows a blob it sends on the control
    /// connection, whether or not the blob could be kept: an agent that read
    /// the rest of one as a request ended, and every container with it.
    #[test]
    fn a_blob_that_does_not_fit_is_read_to_its_end() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for a tmpfs");
            return;
        }
        let root = scratch("full-blob");
        sys::mount(c"tmpfs", &sys::cstr(&root).unwrap(), c"tmpfs", 0, Some(c"size=64k")).unwrap();
        let blob = vec![7; 300 << 10];
        let sent = [&blob[..], b"next"].concat();
        let begin = LayerBegin { digest: D1, media_type: "application/vnd.oci.image.layer.v1.tar", size: blob.len() as u64 };
        let mut full = &sent[..];
        let no_space = stage_blob(&mut full, &begin, &root, 0);
        let left = fs::read_dir(&root).unwrap().count();
        // A file that can't even be made.
        fs::create_dir_all(blob_tmp(&root, D1, 1).unwrap().join("in the way")).unwrap();
        let mut blocked = &sent[..];
        let not_made = stage_blob(&mut blocked, &begin, &root, 1);
        sys::umount(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(no_space.unwrap_err().kind(), io::ErrorKind::StorageFull);
        assert_eq!(full, b"next");
        assert_eq!(left, 0, "the part that fitted is deleted");
        assert!(not_made.is_err());
        assert_eq!(blocked, b"next");
    }
}
