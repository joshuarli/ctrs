//! The guest's layer store: compressed layer blobs arrive from the host over
//! vsock and are unpacked once into `layers/<hex>/`, ready to be stacked by
//! overlayfs. A layer directory only appears, by rename, once it is complete,
//! and is only used once `<hex>.done` beside it says its files are on disk:
//! a VM that stops before the guest flushes can keep a layer's names but
//! lose its contents, leaving every file empty.

use std::fs;
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ctrs_proto::LayerBegin;
#[cfg(test)]
use ctrs_proto::LayerStored;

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
        let mut file = fs::File::create(&blob)?;
        let mut limited = stream.take(begin.size);
        io::copy(&mut limited, &mut file)?;
        io::copy(&mut limited, &mut io::sink())?;
        if file.metadata()?.len() != begin.size {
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
    let result = (|| -> io::Result<u64> {
        let file = fs::File::open(blob)?;
        let len = file.metadata()?.len();
        if len != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("layer blob is {len} bytes, not {size}")));
        }
        unpack(&mut file.take(size), media_type, &tmp, size)
    })();
    match result.and_then(|unpacked| install(root, digest, &tmp, &dir(root, digest)?).map(|()| unpacked)) {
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
    let result = (|| -> io::Result<u64> {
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
    match result.and_then(|unpacked| install(root, begin.digest, &tmp, &dir(root, begin.digest)?).map(|()| unpacked)) {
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
fn install(root: &Path, digest: &str, tmp: &Path, final_dir: &Path) -> io::Result<()> {
    if present(root, digest) {
        let _ = fs::remove_dir_all(tmp);
        return Ok(());
    }
    sync_fs(tmp)?;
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
    fs::File::create(marker(root, digest)?)?.sync_all()?;
    fs::File::open(root)?.sync_all()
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

/// Flushes the filesystem holding `path` to disk.
fn sync_fs(path: &Path) -> io::Result<()> {
    let f = fs::File::open(path)?;
    // SAFETY: a valid descriptor that outlives the call.
    sys::check(unsafe { libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&f)) } as _, "syncfs")?;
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

/// The most a layer may expand to. The blob's digest covers only its
/// compressed bytes, so a tiny, digest-valid layer could otherwise expand
/// without limit onto the disk (on a Linux host or in WSL, the host's own).
/// 256x the compressed size, never below 1 GiB nor above 64 GiB.
fn expansion_cap(compressed: u64) -> u64 {
    compressed.saturating_mul(256).clamp(1 << 30, 64 << 30)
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
fn unpack(blob: &mut (impl Read + Send), media_type: &str, dest: &Path, compressed: u64) -> io::Result<u64> {
    let mut tar = decoded(blob, media_type, compressed)?;
    if !(media_type.ends_with("gzip") || media_type.ends_with("zstd")) {
        return untar(tar, dest);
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
        untar(Decoded { rx, read: read_tx, chunk: Vec::new(), at: 0, ended: false }, dest)
    })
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
        Box::new(
            ruzstd::decoding::StreamingDecoder::new(zstd_data_frame(buffered)?)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("zstd: {e}")))?,
        )
    } else {
        Box::new(buffered)
    };
    Ok(Capped { inner, left: expansion_cap(compressed) })
}

fn zstd_data_frame(mut stream: impl Read) -> io::Result<impl Read> {
    let mut prefix = [0; 4];
    loop {
        stream.read_exact(&mut prefix)?;
        if u32::from_le_bytes(prefix) & 0xffff_fff0 != 0x184d_2a50 {
            return Ok(io::Cursor::new(prefix).chain(stream));
        }
        stream.read_exact(&mut prefix)?;
        let size = u64::from(u32::from_le_bytes(prefix));
        if io::copy(&mut (&mut stream).take(size), &mut io::sink())? != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated zstd skippable frame"));
        }
    }
}

/// Unpacks a layer tarball, translating OCI whiteouts into the form overlayfs
/// reads: `.wh.name` becomes a 0:0 character device `name`, and
/// `.wh..wh..opq` marks its directory opaque. Everything else is made as
/// containerd makes it. The layer's root keeps its own metadata.
fn untar(reader: impl Read, dest: &Path) -> io::Result<u64> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_preserve_mtime(false);
    archive.set_overwrite(true);
    let mut total = 0u64;
    let mut dirs = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let name = path.file_name().map(|n| n.as_bytes()).unwrap_or_default();
        if let Some(hidden) = name.strip_prefix(b".wh.") {
            // `.wh.`, `.wh..` and `.wh...` would hide the directory itself or its parent.
            if matches!(hidden, b"" | b"." | b"..") {
                return Err(escapes());
            }
            let parent = whiteout_dir(dest, path.parent().unwrap_or(Path::new("")))?;
            if hidden == b".wh..opq" {
                let p = sys::cstr(&parent)?;
                // SAFETY: valid NUL-terminated path, name and a 1-byte value.
                let ret = unsafe {
                    libc::setxattr(p.as_ptr(), c"trusted.overlay.opaque".as_ptr(), b"y".as_ptr().cast(), 1, 0)
                };
                sys::check(ret as _, "mark opaque")?;
            } else {
                let target = parent.join(std::ffi::OsStr::from_bytes(hidden));
                let _ = fs::remove_file(&target);
                let _ = fs::remove_dir_all(&target);
                sys::mknod(&sys::cstr(&target)?, libc::S_IFCHR, 0, 0)?;
            }
            continue;
        }
        total += entry.size();
        let (xattrs, times) = pax(&mut entry)?;
        // A name from `/` is one in the layer, not the host's. One with `..`
        // is refused: a layer recorded as loaded with files missing is a
        // silent corruption.
        let target = super::copy::checked_join(dest, &path)?;
        if target == dest {
            continue;
        }
        place(&mut entry, dest, &target)?;
        if is_node(kind) || kind.is_hard_link() {
            own(&target, entry.header())?;
        }
        for (key, value) in xattrs {
            set_pax_xattr(&target, &key, &value);
        }
        if kind.is_dir() {
            dirs.push((target, times));
        } else {
            times.set(&target)?;
        }
    }
    set_dir_times(dest, &dirs)?;
    Ok(total)
}

fn is_node(kind: tar::EntryType) -> bool {
    kind.is_fifo() || kind.is_character_special() || kind.is_block_special()
}

/// Makes an entry at `target`, its path under `dest`: a file, directory or
/// link as tar-rs unpacks it, and a pipe or a device with its numbers. It
/// replaces what is there, unless both are directories. Its parent is made if missing, and has to be inside `dest` once the links
/// that earlier entries made are followed. A kind that is none of these is
/// refused: tar-rs would make a regular file of it.
pub(crate) fn place<R: Read>(entry: &mut tar::Entry<'_, R>, dest: &Path, target: &Path) -> io::Result<()> {
    use tar::EntryType as Kind;
    let kind = entry.header().entry_type();
    let unpacked = match kind {
        _ if is_node(kind) => return make_node(dest, target, entry.header()).map_err(|e| io::Error::new(e.kind(), format!("failed to unpack `{}`: {e}", target.display()))),
        // tar-rs keeps a link to a directory in a directory's place.
        Kind::Directory => clear_other(dest, target, true).and_then(|_| entry.unpack_in(dest)),
        // It replaces a file with a file, and stops at a directory before it
        // reads the entry. Looking first would cost every file a lookup.
        Kind::Regular | Kind::Continuous | Kind::GNUSparse | Kind::Symlink | Kind::Link => match entry.unpack_in(dest) {
            Err(_) if clear_other(dest, target, false)? => entry.unpack_in(dest),
            done => done,
        },
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unhandled tar header type {} of {}", kind.as_byte(), target.strip_prefix(dest).unwrap_or(target).display()))),
    };
    if unpacked? { Ok(()) } else { Err(escapes()) }
}

/// Deletes what is at `target` if it is not a directory and the entry to come
/// is one (`dir`), or the other way round. Whether it did.
fn clear_other(dest: &Path, target: &Path, dir: bool) -> io::Result<bool> {
    // `dest` itself can be a link to the directory.
    if target == dest || !fs::symlink_metadata(target).is_ok_and(|m| m.is_dir() != dir) {
        return Ok(false);
    }
    let path = resolve(&dest.canonicalize()?, dest, target, false)?;
    if dir { fs::remove_file(&path)? } else { fs::remove_dir_all(&path)? }
    Ok(true)
}

/// `target` with the links in its parent followed, which has to stay in
/// `root`, a canonical path that `dest` names. `make` makes a missing parent.
fn resolve(root: &Path, dest: &Path, target: &Path, make: bool) -> io::Result<PathBuf> {
    let mut path = root.to_path_buf();
    let mut rest = target.strip_prefix(dest).map_err(io::Error::other)?.components().peekable();
    while let Some(part) = rest.next() {
        path.push(part);
        if rest.peek().is_none() {
            break;
        }
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => {
                path = path.canonicalize()?;
                if !path.starts_with(root) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "its parent is outside the layer"));
                }
            }
            Ok(_) => {}
            Err(e) if make && e.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
            Err(e) => return Err(e),
        }
    }
    Ok(path)
}

/// A pipe or a device, in place of whatever was there. A container can only
/// use a device that its cgroup allows (`devices.rs`), whoever made the node,
/// so any numbers are taken, as containerd takes them: 0:0 is a whiteout.
fn make_node(dest: &Path, target: &Path, header: &tar::Header) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = resolve(&dest.canonicalize()?, dest, target, true)?;
    if !clear_other(dest, target, false)?
        && let Err(e) = fs::remove_file(&path)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let kind = match header.entry_type() {
        tar::EntryType::Char => libc::S_IFCHR,
        tar::EntryType::Block => libc::S_IFBLK,
        _ => libc::S_IFIFO,
    };
    let number = |n: io::Result<Option<u32>>| n.map(Option::unwrap_or_default);
    let (major, minor) = if kind == libc::S_IFIFO { (0, 0) } else { (number(header.device_major())?, number(header.device_minor())?) };
    let mode = header.mode()? & 0o7777;
    sys::mknod(&sys::cstr(&path)?, kind | mode, major, minor)?;
    // mknod applied the umask.
    fs::set_permissions(&path, fs::Permissions::from_mode(mode))
}

/// Gives a node, or the file a hard link names, its header's owner and mode.
/// A change of owner drops the mode's set-ID bits and a capability, which an
/// archive may not repeat for a hard link, so what is right already stays.
fn own(target: &Path, header: &tar::Header) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let id = |v: u64| u32::try_from(v).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("owner id {v} is too large")));
    let (uid, gid, mode) = (id(header.uid()?)?, id(header.gid()?)?, header.mode()? & 0o7777);
    let was = fs::symlink_metadata(target)?;
    let moved = (was.uid(), was.gid()) != (uid, gid);
    if moved {
        std::os::unix::fs::lchown(target, Some(uid), Some(gid))?;
    }
    if !was.file_type().is_symlink() && (moved || was.mode() & 0o7777 != mode) {
        fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// An entry's times, as Docker sets them: the access time is no older than
/// the modification time, which it is without one of its own, and a time
/// before 1970 or after 2262 is 1970.
#[derive(Clone, Copy)]
pub(crate) struct Times([libc::timespec; 2]);

impl Times {
    /// Seconds and nanoseconds since 1970.
    fn new(atime: Option<(i64, i64)>, mtime: (i64, i64)) -> Times {
        const LAST: i64 = i64::MAX / 1_000_000_000;
        let bound = |(sec, nsec): (i64, i64)| if (0..LAST).contains(&sec) { libc::timespec { tv_sec: sec as _, tv_nsec: nsec as _ } } else { libc::timespec { tv_sec: 0, tv_nsec: 0 } };
        Times([bound(atime.unwrap_or(mtime).max(mtime)), bound(mtime)])
    }

    /// Sets them on `path`, on a link itself rather than its target.
    pub(crate) fn set(self, path: &Path) -> io::Result<()> {
        let c = sys::cstr(path)?;
        // SAFETY: a valid NUL-terminated path and an array of two timespecs.
        let set = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), self.0.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
        sys::check(set as _, &format!("set times of {}", path.display())).map(drop)
    }
}

/// Sets the directories' times once everything in them is made, which
/// changes them. A later entry can have put something else in a directory's
/// place, or a link in its parent's: one that is no longer there is left out.
pub(crate) fn set_dir_times(dest: &Path, dirs: &[(PathBuf, Times)]) -> io::Result<()> {
    let root = dest.canonicalize()?;
    for (dir, times) in dirs {
        let Ok(path) = resolve(&root, dest, dir, false) else { continue };
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            times.set(&path)?;
        }
    }
    Ok(())
}

/// What an entry's pax keywords say: its times, which its header may only
/// have in whole seconds, and the `SCHILY.xattr.*` ones filtered to Linux
/// xattr namespaces. tar-rs applies these verbatim and fails the whole
/// entry on the first setxattr error, which rejects archives made by
/// macOS tooling (`com.apple.provenance` et al. have no Linux
/// namespace); filtering here keeps real xattrs (`user.*`, `security.*`,
/// `trusted.*`, `system.*`) working while foreign ones are skipped.
pub(crate) fn pax<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<(Vec<(Vec<u8>, Vec<u8>)>, Times)> {
    let mut out = Vec::new();
    let (mut atime, mut mtime) = (None, (entry.header().mtime().ok().and_then(|t| i64::try_from(t).ok()).unwrap_or(0), 0));
    let Some(exts) = entry.pax_extensions()? else { return Ok((out, Times::new(atime, mtime))) };
    for e in exts.flatten() {
        match e.key_bytes() {
            b"mtime" => mtime = pax_time(e.value_bytes()).unwrap_or(mtime),
            b"atime" => atime = pax_time(e.value_bytes()),
            _ => {}
        }
        let Some(key) = e.key_bytes().strip_prefix(b"SCHILY.xattr.") else { continue };
        if key.starts_with(b"user.") || key.starts_with(b"trusted.") || key.starts_with(b"security.") || key.starts_with(b"system.") {
            out.push((key.to_vec(), e.value_bytes().to_vec()));
        }
    }
    Ok((out, Times::new(atime, mtime)))
}

/// A pax time, `SECONDS[.FRACTION]`, as seconds and nanoseconds. The digits
/// after the ninth are dropped, and the fraction of a time before 1970.
fn pax_time(value: &[u8]) -> Option<(i64, i64)> {
    let (sec, fraction) = std::str::from_utf8(value).ok()?.split_once('.').unwrap_or((std::str::from_utf8(value).ok()?, ""));
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let nsec: String = fraction.chars().chain("000000000".chars()).take(9).collect();
    Some((sec.parse().ok()?, nsec.parse().ok()?))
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
pub(super) mod tests {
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

    /// One archive entry, and what `ls` has to say of it once unpacked.
    pub(in super::super) struct Row<'a> {
        name: &'a str,
        kind: tar::EntryType,
        mode: u32,
        owner: (u64, u64),
        /// As a pax record writes it.
        mtime: &'a str,
        device: (u32, u32),
        link: &'a str,
    }

    impl<'a> Row<'a> {
        const fn new(kind: tar::EntryType, name: &'a str, mode: u32) -> Row<'a> {
            Row { name, kind, mode, owner: (0, 0), mtime: "1000000000", device: (0, 0), link: "" }
        }
    }

    /// Every kind of entry, with the owners, modes and times that go wrong.
    pub(in super::super) const EVERY_KIND: [Row<'static>; 13] = {
        use tar::EntryType as Kind;
        [
            Row { mtime: "1100000000", ..Row::new(Kind::Directory, "d", 0o2755) },
            Row { mtime: "0", ..Row::new(Kind::Directory, "d/epoch", 0o1777) },
            Row { mtime: "-86400", ..Row::new(Kind::Directory, "d/before", 0o755) },
            Row { mtime: "1234567890.123456", ..Row::new(Kind::Regular, "d/file", 0o4755) },
            Row { mtime: "0", ..Row::new(Kind::Regular, "d/old", 0o644) },
            Row { mtime: "-86400.5", ..Row::new(Kind::Regular, "d/older", 0o644) },
            Row { mtime: "5000000000", ..Row::new(Kind::Regular, "d/far", 0) },
            Row { link: "file", mtime: "1200000000.5", ..Row::new(Kind::Symlink, "d/link", 0o777) },
            Row { owner: (7, 8), ..Row::new(Kind::Fifo, "d/pipe", 0o666) },
            Row { device: (1, 3), ..Row::new(Kind::Char, "d/null", 0o666) },
            Row { device: (7, 300), owner: (0, 6), ..Row::new(Kind::Block, "d/disk", 0o660) },
            Row { mtime: "1300000000", ..Row::new(Kind::Char, "d/whiteout", 0o600) },
            Row { mtime: "1400000000", device: (4, 5), ..Row::new(Kind::Char, "d/made/on/the/way", 0o620) },
        ]
    };

    pub(in super::super) fn archive_of(rows: &[Row]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for row in rows {
            let mut h = header(0, row.mode);
            h.set_entry_type(row.kind);
            h.set_uid(row.owner.0);
            h.set_gid(row.owner.1);
            h.set_device_major(row.device.0).unwrap();
            h.set_device_minor(row.device.1).unwrap();
            // Whole seconds here too, as every writer has them, and none before 1970.
            h.set_mtime(pax_time(row.mtime.as_bytes()).unwrap().0.try_into().unwrap_or(0));
            b.append_pax_extensions([("mtime", row.mtime.as_bytes())]).unwrap();
            if row.link.is_empty() { b.append_data(&mut h, row.name, io::empty()).unwrap() } else { b.append_link(&mut h, row.name, row.link).unwrap() }
        }
        b.into_inner().unwrap()
    }

    /// Checks each of `rows` in `dest`, owners only if `owners`.
    pub(in super::super) fn check_rows(dest: &Path, rows: &[Row], owners: bool) {
        use std::os::unix::fs::MetadataExt;
        let mut wrong = Vec::new();
        for row in rows {
            let m = match fs::symlink_metadata(dest.join(row.name)) {
                Ok(m) => m,
                Err(e) => {
                    wrong.push(format!("{}: {e}", row.name));
                    continue;
                }
            };
            let kind = match row.kind {
                tar::EntryType::Directory => libc::S_IFDIR,
                tar::EntryType::Symlink => libc::S_IFLNK,
                tar::EntryType::Fifo => libc::S_IFIFO,
                tar::EntryType::Char => libc::S_IFCHR,
                tar::EntryType::Block => libc::S_IFBLK,
                _ => libc::S_IFREG,
            };
            let time = if row.mtime.starts_with('-') { (0, 0) } else { pax_time(row.mtime.as_bytes()).unwrap() };
            // Looking into a directory or through a link can move its own.
            let atime = if m.is_dir() || m.is_symlink() { time } else { (m.atime(), m.atime_nsec()) };
            let owner = if owners { (u64::from(m.uid()), u64::from(m.gid())) } else { row.owner };
            let is = format!("{:o}, owner {owner:?}, device {:?}, modified {:?}, read {atime:?}", m.mode(), (libc::major(m.rdev()), libc::minor(m.rdev())), (m.mtime(), m.mtime_nsec()));
            let should = format!("{:o}, owner {:?}, device {:?}, modified {time:?}, read {time:?}", kind | row.mode, row.owner, row.device);
            if is != should {
                wrong.push(format!("{} is {is}\n    not {should}", row.name));
            }
        }
        assert!(wrong.is_empty(), "{} of {} entries:\n{}", wrong.len(), rows.len(), wrong.join("\n"));
    }

    fn unpacked(bytes: &[u8], dest: &Path) -> io::Result<u64> {
        untar(Capped { inner: bytes, left: u64::MAX }, dest)
    }

    pub(in super::super) fn can_make_devices() -> bool {
        let d = scratch("mknod");
        let made = sys::mknod(&sys::cstr(d.join("n")).unwrap(), libc::S_IFCHR | 0o600, 1, 3).is_ok();
        fs::remove_dir_all(&d).unwrap();
        if !made {
            eprintln!("skipped: needs root for mknod");
        }
        made
    }

    /// CTRS-269: pipes and devices came out as empty regular files,
    /// directories with the time of the unpack, and time 0 as 1.
    #[test]
    fn every_entry_becomes_what_its_header_says() {
        if !can_make_devices() {
            return;
        }
        let dest = scratch("kinds");
        unpacked(&archive_of(&EVERY_KIND), &dest).unwrap();
        check_rows(&dest, &EVERY_KIND, true);
        fs::remove_dir_all(&dest).unwrap();
    }

    #[test]
    fn an_entry_of_an_unknown_kind_is_refused_by_name() {
        let dest = scratch("odd-kind");
        let err = unpacked(&archive_of(&[Row::new(tar::EntryType::new(b'V'), "label", 0o644)]), &dest).unwrap_err();
        assert_eq!(err.to_string(), "unhandled tar header type 86 of label");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
        fs::remove_dir_all(&dest).unwrap();
    }

    /// The last entry of a name is the one that stays, whatever they are.
    #[test]
    fn an_entry_replaces_what_an_earlier_one_made() {
        use tar::EntryType::{Directory, Fifo, Regular, Symlink};
        let dest = scratch("replaced");
        for (n, first) in [Directory, Fifo, Regular, Symlink].into_iter().enumerate() {
            for (m, then) in [Directory, Fifo, Regular, Symlink].into_iter().enumerate() {
                let d = dest.join(format!("{n}{m}"));
                fs::create_dir(&d).unwrap();
                let link = |k| if k == Symlink { "elsewhere" } else { "" };
                let mode = |k| if k == Symlink { 0o777 } else { 0o640 };
                let rows = [Row { link: link(first), ..Row::new(first, "x", mode(first)) }, Row { link: link(then), mtime: "2000", ..Row::new(then, "x", mode(then)) }];
                unpacked(&archive_of(&rows), &d).unwrap_or_else(|e| panic!("{first:?} then {then:?}: {e}"));
                check_rows(&d, &rows[1..], false);
            }
        }
        fs::remove_dir_all(&dest).unwrap();
    }

    /// Pipes, replacing and directory times go through no link that leads
    /// out of the layer. A pipe stands for devices too, and needs no root.
    #[test]
    fn nothing_is_made_replaced_or_dated_outside_the_layer() {
        use std::os::unix::fs::MetadataExt;
        use tar::EntryType::{Directory, Fifo, Regular, Symlink};
        let base = scratch("outside");
        let outside = base.join("outside");
        for link in [outside.to_str().unwrap(), "../outside", "in/../../outside"] {
            for (kind, name) in [(Fifo, "out/new"), (Fifo, "out/dir"), (Fifo, "out/made/new"), (Regular, "out/dir"), (Directory, "out/file"), (Fifo, "out/dir/under")] {
                let _ = fs::remove_dir_all(&outside);
                fs::create_dir_all(outside.join("dir")).unwrap();
                fs::write(outside.join("file"), "kept").unwrap();
                let dest = base.join("dest");
                fs::create_dir(&dest).unwrap();
                let rows = [Row::new(Directory, "in", 0o755), Row { link, ..Row::new(Symlink, "out", 0o777) }, Row::new(kind, name, 0o644)];
                unpacked(&archive_of(&rows), &dest).expect_err(name);
                let mut left: Vec<_> = fs::read_dir(&outside).unwrap().map(|e| e.unwrap().file_name()).collect();
                left.sort();
                assert_eq!(left, ["dir", "file"], "{kind:?} {name} through {link}");
                assert_eq!(fs::read_dir(outside.join("dir")).unwrap().count(), 0);
                assert_eq!(fs::read(outside.join("file")).unwrap(), b"kept");
                fs::remove_dir_all(&dest).unwrap();
            }
            // Directories that a later entry replaced with a link outside.
            let dest = base.join("dest");
            fs::create_dir(&dest).unwrap();
            let was = fs::metadata(outside.join("dir")).unwrap().mtime();
            let rows = [Row::new(Directory, "in", 0o755), Row::new(Directory, "out", 0o755), Row::new(Directory, "out/dir", 0o755), Row { link, ..Row::new(Symlink, "out", 0o777) }];
            unpacked(&archive_of(&rows), &dest).unwrap();
            assert_eq!(fs::metadata(outside.join("dir")).unwrap().mtime(), was, "{link}");
            assert_ne!(fs::metadata(&outside).unwrap().mtime(), 1_000_000_000, "{link}");
            check_rows(&dest, &rows[3..], false);
            fs::remove_dir_all(&dest).unwrap();
        }
        fs::remove_dir_all(&base).unwrap();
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
}
