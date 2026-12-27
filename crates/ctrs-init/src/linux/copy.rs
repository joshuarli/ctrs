//! `docker cp`: files into and out of containers, one vsock connection per
//! copy. Each copy runs in a forked child, so a large archive never stalls
//! the event loop. The child chroots into the container (its live root, or a
//! private mount of its layers and volumes when it is not running), so links resolve
//! inside the container and nothing outside it is reachable.

use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::PathBuf;

use ctrs_proto::{COPY_PORT, CopySpec, FsEntry, Msg, copy_flags, copy_op};

use super::container::{self, Paths};
use super::inroot::{self, Last};
use super::sys;

pub fn listen() -> io::Result<OwnedFd> {
    super::relay::listen_vsock(COPY_PORT)
}

/// How long `docker top` may take to read the processes.
const TOP_SECS: libc::c_uint = 10;

/// The id, init pid and cgroup of a container that runs.
pub type Running<'a> = (&'a str, libc::pid_t, Option<&'a std::path::Path>);

/// Accepts every pending copy and forks a child for each.
pub fn accept(listener: &OwnedFd, running: &[Running<'_>], paths: &Paths) {
    let agent = std::process::id();
    loop {
        // SAFETY: accept4 on a listening socket we own; the fd is owned immediately.
        let fd = unsafe { libc::accept4(listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) };
        if fd < 0 {
            return;
        }
        // SAFETY: a fresh descriptor from accept4.
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        // Copy-out archives are bulk guest→host streams; give the socket
        // room before the child inherits it.
        sys::sock_buffers(sock.as_raw_fd(), 4 << 20);
        // SAFETY: the child only uses what it inherited, then exits.
        match unsafe { sys::fork() } {
            Ok(0) => {
                super::agent::first_to_go();
                let code = match job(sock, running, paths, agent) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("ctrs-init: copy: {e}");
                        1
                    }
                };
                // SAFETY: leaving the child without running the parent's destructors.
                unsafe { libc::_exit(code) }
            }
            Err(e) => eprintln!("ctrs-init: copy: {e}"),
            // The parent's copy closes here; the agent reaps the child like any other.
            Ok(_) => drop(sock),
        }
    }
}

fn job(sock: OwnedFd, running: &[Running<'_>], paths: &Paths, agent: u32) -> io::Result<()> {
    let fd = sock.as_raw_fd();
    // Only the connection (and the console) stays open: the child must not
    // hold the agent's pipes, which would keep containers' stdin from closing.
    // SAFETY: closing descriptor ranges in this process.
    unsafe {
        libc::syscall(libc::SYS_close_range, 3, (fd - 1).max(3) as libc::c_uint, 0);
        libc::syscall(libc::SYS_close_range, (fd + 1) as libc::c_uint, libc::c_uint::MAX, 0);
    }
    let mut conn = fs::File::from(sock);
    let mut frame = Vec::new();
    read_frame(&mut conn, &mut frame)?;
    let spec = match ctrs_proto::decode(&frame) {
        Ok(Msg::Copy(c)) => c,
        Ok(Msg::LayerBegin(begin)) => {
            super::agent::end_with(agent);
            return stream_layer(&mut conn, &begin, paths);
        }
        Ok(Msg::LayerFetch(fetch)) => {
            super::agent::end_with(agent);
            return fetch_layer(&mut conn, &fetch, paths);
        }
        Ok(Msg::CollectLayers(keep)) => return collect_layers(&mut conn, keep, paths),
        Ok(Msg::TopQuery { id, ps_args }) => {
            super::agent::end_with(agent);
            // Reading of a process waits for its memory map, which it keeps
            // while it maps a file of a network folder that does not answer.
            // SAFETY: ends this process with SIGALRM, whose action it has not set.
            unsafe { libc::alarm(TOP_SECS) };
            let mut out = Vec::new();
            super::ps::answer(&mut out, id, running.iter().find(|r| r.0 == id).and_then(|r| r.2), ps_args);
            super::agent::no_longer_than_a_frame(&mut out);
            return conn.write_all(&out);
        }
        Ok(other) => return reply_error(&mut conn, &format!("expected a copy request, got {other:?}")),
        Err(e) => return reply_error(&mut conn, &format!("bad frame: {e:?}")),
    };
    let result = match spec.op {
        copy_op::FILL => {
            super::agent::end_with(agent);
            return match own_mounts().and_then(|()| container::fill_volumes(paths, spec.id, spec.layers, spec.mounts)) {
                Ok(()) => ack(&mut conn),
                Err(e) => reply_error(&mut conn, &super::data_disk::explain(&e)),
            };
        }
        copy_op::REMOVED => {
            super::agent::end_with(agent);
            return match super::trash::wait(&paths.removed(), spec.layers) {
                Ok(()) => ack(&mut conn),
                Err(e) => reply_error(&mut conn, &e.to_string()),
            };
        }
        // These read the writable layer itself, next to the image's layers.
        copy_op::DIFF | copy_op::COMMIT => layer_job(&mut conn, &spec, paths),
        _ => {
            if let Err(e) = enter(&spec, running, paths) {
                return reply_error(&mut conn, &format!("container {}: {e}", spec.id));
            }
            match spec.op {
                copy_op::IN => copy_in(&mut conn, &spec),
                copy_op::OUT | copy_op::STAT => copy_out(&mut conn, &spec),
                copy_op::EXPORT => export(&mut conn, spec.flags),
                op => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("unknown copy op {op}"))),
            }
        }
    };
    match result {
        Ok(()) => Ok(()),
        Err(e) => reply_error(&mut conn, &super::data_disk::explain(&e)),
    }
}

/// Gives this process mounts of its own, which disappear with it.
fn own_mounts() -> io::Result<()> {
    // SAFETY: unshare with a valid flag.
    sys::check(unsafe { libc::unshare(libc::CLONE_NEWNS) } as _, "unshare")?;
    sys::remount(c"/", libc::MS_REC | libc::MS_PRIVATE)
}

/// Makes the container's root this process's `/`.
fn enter(spec: &CopySpec<'_>, running: &[Running<'_>], paths: &Paths) -> io::Result<()> {
    // The host lets one copy at a time mount the root of a stopped container,
    // but several into a running one, which may end meanwhile. Two overlays
    // must not write to one layer: whoever writes holds its directory until
    // this process ends, and whoever mounts it waits for that.
    let writes = spec.op == copy_op::IN;
    let upper = fs::File::open(paths.containers.join(spec.id).join("upper")).ok();
    let pid = running.iter().find(|(id, ..)| *id == spec.id).map(|(_, pid, _)| *pid);
    if let (Some(upper), true, true) = (&upper, writes, pid.is_some()) {
        upper.lock_shared()?;
    }
    if !pid.map_or(Ok(false), |pid| in_live_root(spec, pid, paths))? {
        if spec.layers.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such container"));
        }
        if let Some(upper) = &upper {
            upper.lock()?;
        }
        own_mounts()?;
        container::mount_stopped(paths, spec.id, spec.layers, spec.mounts)?;
    }
    if writes {
        std::mem::forget(upper);
    }
    // SAFETY: valid NUL-terminated paths.
    unsafe {
        sys::check(libc::chroot(c".".as_ptr()) as _, "chroot")?;
        sys::check(libc::chdir(c"/".as_ptr()) as _, "chdir")?;
    }
    Ok(())
}

/// How long the agent may take to undo the mounts of a container that ended.
const UNMOUNT_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// Makes the root of a container that ran when it was last looked at the
/// working directory. False: it has ended since, and the agent has undone its
/// mounts.
fn in_live_root(spec: &CopySpec<'_>, pid: libc::pid_t, paths: &Paths) -> io::Result<bool> {
    let base = paths.containers.join(spec.id);
    let rootfs = base.join("rootfs");
    let dev = |path: &std::path::Path| fs::metadata(path).map(|m| m.dev()).ok();
    // The overlay the agent mounted for it is another filesystem.
    let mounted = |at: &std::path::Path| dev(at).is_some_and(|at| dev(&base).is_some_and(|under| at != under));
    // An export is the container's own filesystem, without its mounts.
    // Through /proc the root shows those (volumes) too.
    let entered = if spec.op == copy_op::EXPORT { std::env::set_current_dir(&rootfs).is_ok_and(|()| mounted(std::path::Path::new("."))) } else { std::env::set_current_dir(format!("/proc/{pid}/root")).is_ok() };
    if entered {
        return Ok(true);
    }
    // Where the agent works, and a mount of layers finds them.
    std::env::set_current_dir(&paths.layers)?;
    let deadline = std::time::Instant::now() + UNMOUNT_WAIT;
    while mounted(&rootfs) {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, "it has just ended, and its root is still mounted: try again"));
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Ok(false)
}

/// The most an archive unpacked via `docker cp` may total. The host is the
/// sender (trusted), so this bounds a buggy or compromised host, not an
/// attacker on the network.
const MAX_COPY: u64 = 64 << 30;

/// Where `unpack_in` puts an archive member: under `dest`, a leading `/`
/// and `.` components dropped (Compose sends `/run/secrets/x`), `..`
/// refused. Used for the pre-check and the xattrs, so neither can reach a
/// path outside the destination.
pub(super) fn checked_join(dest: &std::path::Path, path: &std::path::Path) -> io::Result<PathBuf> {
    use std::path::Component;
    let mut out = dest.to_path_buf();
    for part in path.components() {
        match part {
            Component::Normal(n) => out.push(n),
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("archive member path {} escapes the destination", path.display())));
            }
        }
    }
    Ok(out)
}

/// Who owns the members `copy_in` unpacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owners {
    /// Root, whatever the archive says.
    Root,
    /// Each member's header.
    Archive,
    /// One uid and gid for every member.
    Fixed(libc::uid_t, libc::gid_t),
}

impl Owners {
    /// From the request, inside the container's root: Docker resolves a
    /// `docker cp -a` user in the container's own files before it reads
    /// the archive.
    fn of(spec: &CopySpec<'_>) -> io::Result<Owners> {
        if !spec.owner.is_empty() {
            let (uid, gid) = container::user_ids(spec.owner).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("failed to look up {} {:?} in container: {}", e.kind.word(), e.name, e.reason())))?;
            return Ok(Owners::Fixed(uid, gid));
        }
        Ok(if spec.flags & copy_flags::KEEP_OWNERS != 0 { Owners::Archive } else { Owners::Root })
    }

    fn ids(self, header: &tar::Header) -> io::Result<Option<(libc::uid_t, libc::gid_t)>> {
        use super::layers::id;
        Ok(match self {
            Owners::Root => None,
            Owners::Archive => Some((id(header.uid()?)?, id(header.gid()?)?)),
            Owners::Fixed(uid, gid) => Some((uid, gid)),
        })
    }
}

/// Gives an unpacked member its owner as Docker's `createTarFile` does:
/// `lchown` on every kind, a hard link included, so the inode it shares
/// takes the link's owner; then the mode again for anything but a link,
/// since a change of owner clears the set-user-ID and set-group-ID bits.
pub(super) fn own(target: &std::path::Path, header: &tar::Header, (uid, gid): (libc::uid_t, libc::gid_t)) -> io::Result<()> {
    let c = sys::cstr(target)?;
    // SAFETY: a valid NUL-terminated path.
    if unsafe { libc::lchown(c.as_ptr(), uid, gid) } != 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("failed to Lchown {:?} for UID {uid}, GID {gid}: {}", target.display().to_string(), super::hostopts::errno_text(&e))));
    }
    let kind = header.entry_type();
    if kind.is_symlink() || kind.is_hard_link() {
        return Ok(());
    }
    let mode = header.mode()? & 0o7777;
    if mode & 0o6000 != 0 {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Makes the member `path` a hard link to the member `link`, in place of a
/// file that is there, as Docker does. tar-rs fails where one is there, and
/// follows a `link` that is itself a symlink, which may lead nowhere: what is
/// linked is the symlink. Works by descriptors alone, as `/proc` in here is
/// the container's, if any.
fn hard_link(dest: &std::path::Path, path: &std::path::Path, link: &std::path::Path) -> io::Result<()> {
    let root = inroot::open_root(dest)?;
    let find = |path: &std::path::Path, parent: Last| {
        checked_join(dest, path)?;
        let name = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok::<_, io::Error>((inroot::open(root.as_fd(), path.parent().unwrap_or(std::path::Path::new("")), parent)?.fd, sys::cstr(std::path::Path::new(name))?))
    };
    let (from, to) = (find(link, Last::Exists)?, find(path, Last::Dir)?);
    // SAFETY: descriptors we own and valid NUL-terminated names, throughout.
    let linked = || match unsafe { libc::linkat(from.0.as_raw_fd(), from.1.as_ptr(), to.0.as_raw_fd(), to.1.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    };
    let there = |(dir, name): &(OwnedFd, std::ffi::CString)| {
        // SAFETY: fstatat into a zeroed stat.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        match unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } {
            0 => Ok((st.st_dev, st.st_ino)),
            _ => Err(io::Error::last_os_error()),
        }
    };
    match linked() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        done => return done,
    }
    if there(&from)? == there(&to)? {
        return Ok(());
    }
    // SAFETY: as above.
    if unsafe { libc::unlinkat(to.0.as_raw_fd(), to.1.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    linked()
}

/// Unpacks the archive that follows into `spec.path`, a directory.
fn copy_in(conn: &mut fs::File, spec: &CopySpec<'_>) -> io::Result<()> {
    let dest = std::path::Path::new(spec.path);
    match fs::metadata(dest) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("notdir: extraction point is not a directory: {}", spec.path))),
        Err(_) => return Err(io::Error::new(io::ErrorKind::NotFound, format!("notfound: Could not find the file {} in container {}", spec.path, spec.id))),
    }
    let owners = Owners::of(spec)?;
    let source: Box<dyn Read + '_> = if spec.flags & copy_flags::CHUNKED != 0 { Box::new(Chunks::new(&mut *conn)) } else { Box::new(&mut *conn) };
    // The host decompresses before it sends, so this bounds the tar's total
    // size, every member included: a buggy or compromised host cannot make
    // the guest unpack without limit.
    let source = super::layers::Capped { inner: source, left: MAX_COPY };
    let mut reader = BufReader::with_capacity(256 * 1024, source);
    {
        let mut archive = tar::Archive::new(&mut reader);
        archive.set_preserve_permissions(true);
        archive.set_preserve_mtime(false);
        archive.set_preserve_ownerships(false);
        archive.set_unpack_xattrs(false);
        archive.set_overwrite(true);
        // A directory's times are set once everything in it is unpacked,
        // which would change them again (Docker's `Unpack` does the same).
        let mut dirs = Vec::new();
        for entry in archive.entries()? {
            let mut entry = entry?;
            // What `git archive` starts with: about the archive, no member.
            if entry.header().entry_type().is_pax_global_extensions() {
                continue;
            }
            let path = entry.path()?.into_owned();
            let xattrs = super::layers::pax_xattrs(&mut entry)?;
            let target = checked_join(dest, &path)?;
            let (kind, mtime) = (entry.header().entry_type(), super::layers::mtime(&mut entry)?);
            if spec.flags & copy_flags::NO_OVERWRITE_DIR_NON_DIR != 0
                && let Ok(m) = fs::symlink_metadata(&target)
                && m.is_dir() != entry.header().entry_type().is_dir()
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("cannot overwrite {} {} with {}", if m.is_dir() { "directory" } else { "non-directory" }, target.display(), if m.is_dir() { "non-directory" } else { "directory" }),
                ));
            }
            if kind.is_hard_link() {
                let link = entry.link_name()?.unwrap_or_default().into_owned();
                hard_link(dest, &path, &link).map_err(|e| io::Error::new(e.kind(), format!("failed to link `{}` to `{}`: {e}", path.display(), link.display())))?;
            } else if !entry.unpack_in(dest)? {
                // unpack_in refuses entries whose paths escape the destination;
                // refuse them loudly too, rather than record a short copy.
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("archive member {} escapes the destination", path.display())));
            }
            if super::layers::is_node(kind) && !super::layers::node(&entry, &target)? {
                continue;
            }
            // Before the xattrs, as Docker's order is: a change of owner
            // drops a file's capabilities.
            if target != dest
                && let Some(ids) = owners.ids(entry.header())?
            {
                own(&target, entry.header(), ids)?;
            }
            for (key, value) in xattrs {
                super::layers::set_pax_xattr(&target, &key, &value);
            }
            // The destination itself (`.`) keeps its own, and a hard link
            // has its target's.
            if kind.is_dir() {
                if target != dest {
                    dirs.push((target, mtime));
                }
            } else if !kind.is_hard_link() {
                super::layers::set_times(&target, mtime)?;
            }
        }
        for (dir, mtime) in &dirs {
            super::layers::set_times(dir, *mtime)?;
        }
    }
    // The archive's trailing padding: read it so the host's writes complete.
    io::copy(&mut reader, &mut io::sink())?;
    drop(reader);
    let mut out = Vec::new();
    Msg::CopyDone.encode(&mut out);
    conn.write_all(&out)
}

/// A `copy_flags::CHUNKED` archive: chunks of `len: u32 LE | bytes`, read
/// as one stream that ends at the empty chunk, with the connection still
/// open for the answer.
struct Chunks<R> {
    inner: R,
    left: u32,
    done: bool,
}

impl<R: Read> Chunks<R> {
    fn new(inner: R) -> Self {
        Chunks { inner, left: 0, done: false }
    }
}

impl<R: Read> Read for Chunks<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.left == 0 {
            if self.done || buf.is_empty() {
                return Ok(0);
            }
            let mut len = [0u8; 4];
            self.inner.read_exact(&mut len)?;
            self.left = u32::from_le_bytes(len);
            self.done = self.left == 0;
        }
        let want = buf.len().min(self.left as usize);
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the archive ended inside a chunk"));
        }
        self.left -= n as u32;
        Ok(n)
    }
}

/// Answers with the path's metadata; for `OUT` an archive of it follows.
fn copy_out(conn: &mut fs::File, spec: &CopySpec<'_>) -> io::Result<()> {
    let path = std::path::Path::new(spec.path);
    let meta = fs::symlink_metadata(path)
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, format!("notfound: Could not find the file {} in container {}", spec.path, spec.id)))?;
    let link = if meta.file_type().is_symlink() { fs::read_link(path)?.to_string_lossy().into_owned() } else { String::new() };
    // Docker names `dir/.` "." (Go's filepath.Base), so the CLI copies the
    // directory's contents rather than the directory.
    let name = if spec.path.ends_with("/.") || spec.path == "." {
        ".".to_owned()
    } else {
        path.file_name().map_or_else(|| "/".to_owned(), |n| n.to_string_lossy().into_owned())
    };
    let entry = FsEntry {
        name: &name,
        mode: meta.mode(),
        size: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec() as u32,
        ino: meta.ino(),
    };
    let mut out = Vec::new();
    Msg::CopyStat { entry, link: &link }.encode(&mut out);
    conn.write_all(&out)?;
    if spec.op == copy_op::STAT {
        return Ok(());
    }
    let mut w = BufWriter::with_capacity(256 * 1024, Sender::new(conn, spec.flags));
    archive(&mut w, |b| {
        // moby's TarResourceRebase: members are named under the path's
        // base, `/` for the root and `.` for `dir/.`, as given.
        let mut links = Links::default();
        if meta.is_dir() {
            append_tree(b, path, std::path::Path::new(&name), &mut links)
        } else {
            append_one(b, path, std::path::Path::new(&name), &meta, &mut links)
        }
    })?;
    w.flush()
}

/// Writes the archive `fill` makes. One it could not finish stays without
/// the end-of-archive blocks, which the host looks for: a builder writes them
/// when it is dropped too, and the part before the failure read as all there is.
fn archive<W: Write>(w: W, fill: impl FnOnce(&mut tar::Builder<W>) -> io::Result<()>) -> io::Result<()> {
    let mut b = tar::Builder::new(w);
    b.follow_symlinks(false);
    match fill(&mut b) {
        Ok(()) => b.finish(),
        Err(e) => {
            std::mem::forget(b);
            Err(e)
        }
    }
}

/// None for what a running container deleted while it was being archived:
/// left out, as Docker leaves it out.
fn still_there<T>(found: io::Result<T>) -> io::Result<Option<T>> {
    match found {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Exactly the bytes a member's header announces, from a file its program
/// may be writing: what it grew by is left out, and what it lost is zeros.
/// The members after it would be read in the wrong place otherwise.
struct Exactly<R> {
    inner: R,
    left: u64,
    ended: bool,
}

impl<R: Read> Read for Exactly<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if want == 0 {
            return Ok(0);
        }
        let mut n = if self.ended { 0 } else { self.inner.read(&mut buf[..want])? };
        if n == 0 {
            self.ended = true;
            buf[..want].fill(0);
            n = want;
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Like `append_dir_all`, but sockets (which tar cannot hold) are skipped,
/// and the kernel's /proc and /sys archive as empty directories.
fn append_tree(b: &mut tar::Builder<impl Write>, src: &std::path::Path, name: &std::path::Path, links: &mut Links) -> io::Result<()> {
    let mut stack = vec![(src.to_path_buf(), name.to_path_buf())];
    while let Some((src, name)) = stack.pop() {
        let Some(meta) = still_there(fs::symlink_metadata(&src))? else { continue };
        append_one(b, &src, &name, &meta, links)?;
        if meta.is_dir() && src != std::path::Path::new("/proc") && src != std::path::Path::new("/sys") {
            let Some(children) = still_there(fs::read_dir(&src))? else { continue };
            let mut children = children.collect::<io::Result<Vec<_>>>()?;
            children.sort_by_key(|e| e.file_name());
            for e in children.into_iter().rev() {
                stack.push((e.path(), name.join(e.file_name())));
            }
        }
    }
    Ok(())
}

/// A header for `meta`, its mode the permission bits alone, as Go's
/// `tar.FileInfoHeader` writes it for Docker: the entry type says the rest.
fn header(meta: &fs::Metadata) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_metadata(meta);
    h.set_mode(meta.mode() & 0o7777);
    h
}

/// The archive name each hard-linked inode went under first, as Docker's
/// archive keeps it (`SeenFiles`): later names of that inode are links to it.
#[derive(Default)]
struct Links(std::collections::HashMap<(u64, u64), PathBuf>);

fn append_one(b: &mut tar::Builder<impl Write>, src: &std::path::Path, name: &std::path::Path, meta: &fs::Metadata, links: &mut Links) -> io::Result<()> {
    let ft = meta.file_type();
    if ft.is_socket() {
        return Ok(());
    }
    // Opened first: a name that has gone must not be the one others link to.
    let mut file = None;
    if ft.is_file() {
        let Some(f) = still_there(fs::File::open(src))? else { return Ok(()) };
        file = Some(f);
    }
    // Every entry, as moby reads it before it knows the kind.
    let cap = file_capability(src);
    let cap = cap.as_deref();
    if !ft.is_dir() && meta.nlink() > 1 {
        match links.0.entry((meta.dev(), meta.ino())) {
            std::collections::hash_map::Entry::Occupied(first) => {
                let mut h = header(meta);
                h.set_entry_type(tar::EntryType::Link);
                h.set_size(0);
                return append_raw(b, &mut h, name, Some(first.get()), cap, io::empty());
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(name.to_path_buf());
            }
        }
    }
    if let Some(f) = file {
        let mut h = header(meta);
        return append_raw(b, &mut h, name, None, cap, Exactly { inner: f, left: meta.len(), ended: false });
    }
    if ft.is_dir() || ft.is_symlink() || ft.is_fifo() || ft.is_char_device() || ft.is_block_device() {
        let mut h = header(meta);
        h.set_size(0);
        if ft.is_symlink() {
            let Some(link) = still_there(fs::read_link(src))? else { return Ok(()) };
            return append_raw(b, &mut h, name, Some(&link), cap, io::empty());
        }
        if ft.is_dir() {
            return append_raw(b, &mut h, &dir_name(name), None, cap, io::empty());
        }
        if ft.is_char_device() || ft.is_block_device() {
            let rdev = meta.rdev();
            h.set_device_major(libc::major(rdev))?;
            h.set_device_minor(libc::minor(rdev))?;
        }
        return append_raw(b, &mut h, name, None, cap, io::empty());
    }
    Ok(())
}

/// The file capability an entry carries, as moby's tar writer carries it:
/// the one extended attribute `docker cp`, `docker export` and `docker
/// commit` put in an archive. go-archive's `ReadSecurityXattrToTarHeader`
/// (v0.2.0, archive.go:226-252), run by `addTarFile` for every entry
/// (archive.go:296, changes.go:415), reads `security.capability` without
/// following a link and records it as `SCHILY.xattr.security.capability`.
/// A v3 blob's root id names the user namespace the archive was built in
/// and means nothing to a reader, so it goes back to v2's 20 bytes.
fn file_capability(src: &std::path::Path) -> Option<Vec<u8>> {
    let c = sys::cstr(src).ok()?;
    let name = c"security.capability";
    // SAFETY: a valid NUL-terminated path and name; a null buffer with a
    // zero size asks for the value's length.
    let size = unsafe { libc::lgetxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    if size <= 0 {
        return None;
    }
    let mut cap = vec![0u8; size as usize];
    // SAFETY: a buffer of exactly the length just asked for.
    let n = unsafe { libc::lgetxattr(c.as_ptr(), name.as_ptr(), cap.as_mut_ptr().cast(), cap.len()) };
    if n < 0 {
        return None;
    }
    cap.truncate(n as usize);
    Some(capability_v2(cap))
}

/// `cap` in the form moby writes: `VFS_CAP_REVISION_3` (24 bytes, whose last
/// four name a root id) as `VFS_CAP_REVISION_2` (20 bytes). Both are the
/// magic's fourth byte, little-endian.
fn capability_v2(mut cap: Vec<u8>) -> Vec<u8> {
    const VFS_CAP_REVISION_2: u8 = 2;
    const VFS_CAP_REVISION_3: u8 = 3;
    const VFS_CAP_REVISION_2_SIZE: usize = 20;
    if cap.len() > 3 && cap[3] == VFS_CAP_REVISION_3 {
        cap[3] = VFS_CAP_REVISION_2;
        cap.truncate(VFS_CAP_REVISION_2_SIZE);
    }
    cap
}

/// Appends `h` named `name`, and linked to `link`, byte for byte as Go's
/// archive/tar writes them, where the tar crate drops `.` components and
/// refuses a leading `/`. A name or link too long for its field goes first
/// as a GNU long-name or long-link entry.
fn append_raw(b: &mut tar::Builder<impl Write>, h: &mut tar::Header, name: &std::path::Path, link: Option<&std::path::Path>, cap: Option<&[u8]>, data: impl io::Read) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let mut long = |kind: tar::EntryType, bytes: &[u8]| -> io::Result<()> {
        let mut ext = tar::Header::new_gnu();
        ext.as_old_mut().name[..13].copy_from_slice(b"././@LongLink");
        ext.set_mode(0o644);
        ext.set_size(bytes.len() as u64 + 1);
        ext.set_entry_type(kind);
        ext.set_cksum();
        let mut body = bytes.to_vec();
        body.push(0);
        b.append(&ext, body.as_slice())
    };
    let put = |field: &mut [u8], bytes: &[u8]| {
        field.fill(0);
        let n = bytes.len().min(field.len());
        field[..n].copy_from_slice(&bytes[..n]);
    };
    let name_bytes = name.as_os_str().as_bytes();
    if let Some(link) = link.map(|l| l.as_os_str().as_bytes()) {
        if link.len() > h.as_old().linkname.len() {
            long(tar::EntryType::GNULongLink, link)?;
        }
        put(&mut h.as_old_mut().linkname, link);
    }
    if name_bytes.len() > h.as_old().name.len() {
        long(tar::EntryType::GNULongName, name_bytes)?;
    }
    if let Some(cap) = cap {
        pax_xattr(b, name, b"security.capability", cap)?;
    }
    put(&mut h.as_old_mut().name, name_bytes);
    h.set_cksum();
    b.append(h, data)
}

/// Writes the pax extended header that gives the entry after it one
/// `SCHILY.xattr.*` record, as Go's archive/tar does for a header whose
/// `PAXRecords` hold one.
fn pax_xattr(b: &mut tar::Builder<impl Write>, name: &std::path::Path, key: &[u8], value: &[u8]) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let mut body = b" SCHILY.xattr.".to_vec();
    body.extend_from_slice(key);
    body.push(b'=');
    body.extend_from_slice(value);
    body.push(b'\n');
    // The record's length counts itself, the space and the newline: a pax
    // record is `"%d %s=%s\n"` with that `%d`.
    let mut len = body.len() + 1;
    loop {
        let total = len.to_string().len() + body.len();
        if total == len {
            break;
        }
        len = total;
    }
    let mut record = len.to_string().into_bytes();
    record.extend_from_slice(&body);
    let mut ext = tar::Header::new_gnu();
    {
        let name = name.as_os_str().as_bytes();
        let base = name.rsplit(|c| *c == b'/').next().unwrap_or(name);
        let long = [b"PaxHeaders.0/" as &[u8], base].concat();
        let field = &mut ext.as_old_mut().name;
        let n = long.len().min(field.len());
        field[..n].copy_from_slice(&long[..n]);
    }
    ext.set_mode(0o644);
    ext.set_size(record.len() as u64);
    ext.set_entry_type(tar::EntryType::XHeader);
    ext.set_cksum();
    b.append(&ext, record.as_slice())
}

/// A directory's member name as moby's `canonicalTarName` writes it, with
/// a trailing slash.
fn dir_name(name: &std::path::Path) -> PathBuf {
    let mut dir = name.as_os_str().to_owned();
    if !dir.as_encoded_bytes().ends_with(b"/") {
        dir.push("/");
    }
    PathBuf::from(dir)
}

fn done(conn: &mut fs::File) -> io::Result<()> {
    let mut out = Vec::new();
    Msg::CopyDone.encode(&mut out);
    conn.write_all(&out)
}

struct Sender<'a> {
    conn: &'a mut fs::File,
    window: Option<Window>,
}

struct Window {
    sent: u64,
    acked: u64,
}

impl<'a> Sender<'a> {
    fn new(conn: &'a mut fs::File, flags: u32) -> Self {
        let window = (flags & copy_flags::WINDOWED != 0).then_some(Window { sent: 0, acked: 0 });
        Sender { conn, window }
    }
}

impl Write for Sender<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(w) = self.window.as_mut() else { return self.conn.write(buf) };
        while w.sent - w.acked >= ctrs_proto::COPY_WINDOW {
            let mut ack = [0u8; 8];
            self.conn.read_exact(&mut ack)?;
            let taken = u64::from_be_bytes(ack);
            if taken < w.acked || taken > w.sent {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("the host acknowledged {taken} of {} copy bytes", w.sent)));
            }
            w.acked = taken;
        }
        let room = (ctrs_proto::COPY_WINDOW - (w.sent - w.acked)) as usize;
        let n = self.conn.write(&buf[..buf.len().min(room)])?;
        w.sent += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.conn.flush()
    }
}

/// `docker export`: everything under `/` (the chroot), entries named
/// without a leading slash, as Docker writes them.
fn export(conn: &mut fs::File, flags: u32) -> io::Result<()> {
    done(conn)?;
    let mut w = BufWriter::with_capacity(256 * 1024, Sender::new(conn, flags));
    archive(&mut w, |b| {
        let mut children = fs::read_dir("/")?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|e| e.file_name());
        let mut links = Links::default();
        for e in children {
            append_tree(b, &e.path(), std::path::Path::new(&e.file_name()), &mut links)?;
        }
        Ok(())
    })?;
    w.flush()
}

/// An overlay whiteout: a 0:0 character device.
fn is_whiteout(m: &fs::Metadata) -> bool {
    m.file_type().is_char_device() && m.rdev() == 0
}

fn is_opaque(path: &std::path::Path) -> bool {
    let Ok(c) = sys::cstr(path) else { return false };
    let mut v = [0u8; 2];
    // SAFETY: valid path and name; reads at most 2 bytes into `v`.
    let n = unsafe { libc::lgetxattr(c.as_ptr(), c"trusted.overlay.opaque".as_ptr(), v.as_mut_ptr().cast(), v.len()) };
    n == 1 && v[0] == b'y'
}

/// `docker diff` and `docker commit`, from the writable layer.
fn layer_job(conn: &mut fs::File, spec: &CopySpec<'_>, paths: &Paths) -> io::Result<()> {
    if spec.layers.is_empty() {
        return reply_error(conn, "no such container");
    }
    // The container's init layer and its image's layers, top first, opened
    // before the chroot below; looked up only with every link resolved
    // inside its own layer.
    let base = paths.containers.join(spec.id);
    let init = base.join(super::initlayer::DIR);
    let legacy = !init.is_dir();
    let lowers: Vec<OwnedFd> = std::iter::once(init)
        .chain(spec.layers.iter().filter_map(|d| super::layers::dir(&paths.layers, d).ok()))
        .filter_map(|d| {
            let c = sys::cstr(&d).ok()?;
            // SAFETY: plain open of a directory; owned right away.
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) };
            // SAFETY: a fresh descriptor when non-negative.
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
        })
        .collect();
    let upper = std::path::PathBuf::from("/");
    let entries = writable_layer(&base.join("upper"), legacy)?;
    done(conn)?;
    if spec.op == copy_op::DIFF {
        let in_lower = |rel: &std::path::Path| {
            for l in &lowers {
                let Some(rel) = rel.to_str() else { continue };
                let Ok(fd) = super::fsview::open_in(l.as_raw_fd(), rel, libc::O_PATH | libc::O_NOFOLLOW) else { continue };
                // SAFETY: fstat into a zeroed stat on a descriptor we own.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
                    continue;
                }
                let whiteout = st.st_mode & libc::S_IFMT == libc::S_IFCHR && st.st_rdev == 0;
                return !whiteout;
            }
            false
        };
        let mut w = BufWriter::new(Sender::new(conn, spec.flags));
        for (rel, m) in &entries {
            let kind = if is_whiteout(m) {
                'D'
            } else if in_lower(rel) {
                'C'
            } else {
                'A'
            };
            writeln!(w, "{kind} /{}", rel.display())?;
        }
        return w.flush();
    }
    // An OCI layer: whiteouts become `.wh.name`, opaque directories get `.wh..wh..opq`.
    let mut w = BufWriter::with_capacity(256 * 1024, Sender::new(conn, spec.flags));
    archive(&mut w, |b| {
        let empty = |b: &mut tar::Builder<_>, name: std::path::PathBuf| -> io::Result<()> {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(0);
            h.set_mode(0o644);
            b.append_data(&mut h, name, io::empty())
        };
        let mut links = Links::default();
        for (rel, m) in &entries {
            if is_whiteout(m) {
                empty(b, whiteout_of(rel))?;
                continue;
            }
            append_one(b, &upper.join(rel), rel, m, &mut links)?;
            if m.is_dir() && is_opaque(&upper.join(rel)) {
                empty(b, rel.join(".wh..wh..opq"))?;
            }
        }
        Ok(())
    })?;
    w.flush()
}

/// The name in a layer that deletes `rel`, whatever bytes that has.
fn whiteout_of(rel: &std::path::Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".wh.");
    name.push(rel.file_name().unwrap_or_default());
    rel.with_file_name(name)
}

/// Every path in the writable layer at `dir`, sorted, from inside a chroot
/// of it. A `legacy` container has no init layer: its `/.dockerenv` is in
/// this layer, and is left out as Docker never shows it.
fn writable_layer(dir: &std::path::Path, legacy: bool) -> io::Result<Vec<(std::path::PathBuf, fs::Metadata)>> {
    let never_started = fs::symlink_metadata(dir).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
    if never_started {
        return Ok(Vec::new());
    }
    // A running container writes its upper layer while we walk it, and could
    // swap a directory for a link to `/` between our look and our read
    // (`docker diff`, `commit --pause=false`). Inside a chroot of the layer
    // that link leads back into the layer, as `enter` does for the others.
    let c = sys::cstr(dir)?;
    // SAFETY: valid NUL-terminated paths.
    unsafe {
        sys::check(libc::chroot(c.as_ptr()) as _, "chroot")?;
        sys::check(libc::chdir(c"/".as_ptr()) as _, "chdir")?;
    }
    let upper = std::path::PathBuf::from("/");
    let mut entries: Vec<(std::path::PathBuf, fs::Metadata)> = Vec::new();
    let mut stack = vec![std::path::PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = upper.join(&rel);
        let Ok(list) = fs::read_dir(&dir) else { continue };
        let mut names: Vec<_> = list.flatten().collect();
        names.sort_by_key(|e| e.file_name());
        for e in names.into_iter().rev() {
            let r = rel.join(e.file_name());
            let Ok(m) = fs::symlink_metadata(e.path()) else { continue };
            if m.is_dir() {
                stack.push(r.clone());
            }
            entries.push((r, m));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    if legacy {
        entries.retain(|(rel, _)| rel != std::path::Path::new(super::container::DOCKER_ENV));
    }
    Ok(entries)
}

/// A layer the host streams as it downloads it, answered on the same
/// connection as `LayerBegin` is on the control connection.
fn stream_layer(conn: &mut fs::File, begin: &ctrs_proto::LayerBegin<'_>, paths: &Paths) -> io::Result<()> {
    let started = std::time::Instant::now();
    let unpacked = super::layers::receive_stream(conn, begin, &paths.layers);
    layer_stored(conn, begin.digest, started, unpacked)
}

/// Unpacks a layer whose blob is a whole file of the host's store on the
/// Mac's share.
fn fetch_layer(conn: &mut fs::File, fetch: &ctrs_proto::LayerFetch<'_>, paths: &Paths) -> io::Result<()> {
    let started = std::time::Instant::now();
    let unpacked = (|| {
        let blob = fs::File::open(fetch.path)?;
        let len = blob.metadata()?.len();
        if len != fetch.size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("layer blob is {len} bytes, not {}", fetch.size)));
        }
        let begin = ctrs_proto::LayerBegin { digest: fetch.digest, media_type: fetch.media_type, size: fetch.size };
        super::layers::receive_stream(&mut blob.chain(&[ctrs_proto::LAYER_COMMIT][..]), &begin, &paths.layers)
    })();
    layer_stored(conn, fetch.digest, started, unpacked)
}

fn layer_stored(conn: &mut fs::File, digest: &str, started: std::time::Instant, unpacked: io::Result<u64>) -> io::Result<()> {
    match unpacked {
        Ok(unpacked_bytes) => {
            let mut out = Vec::new();
            Msg::LayerStored(ctrs_proto::LayerStored { unpacked_bytes, elapsed_ns: started.elapsed().as_nanos() as u64 }).encode(&mut out);
            conn.write_all(&out)
        }
        Err(e) => reply_error(conn, &format!("unpack {digest}: {}", super::data_disk::explain(&e))),
    }
}

/// Frees the unpacked layers the host no longer uses. The host lets nobody
/// start to use a layer until it has the answer, so that goes out once the
/// others are out of the store, before their files are deleted.
fn collect_layers(conn: &mut fs::File, keep: ctrs_proto::StrList<'_>, paths: &Paths) -> io::Result<()> {
    if !paths.handed_over && let Err(e) = super::layers::set_aside(&paths.layers, keep.iter()) {
        return reply_error(conn, &format!("collect layers: {}", super::data_disk::explain(&e)));
    }
    ack(conn)?;
    super::layers::delete_stale(&paths.layers)
}

fn ack(conn: &mut fs::File) -> io::Result<()> {
    let mut out = Vec::new();
    Msg::Ack.encode(&mut out);
    conn.write_all(&out)
}

fn reply_error(conn: &mut fs::File, msg: &str) -> io::Result<()> {
    let mut out = Vec::new();
    Msg::Error(msg).encode(&mut out);
    conn.write_all(&out)
}

fn read_frame(conn: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.resize(4, 0);
    conn.read_exact(&mut buf[..4])?;
    let len = ctrs_proto::frame_len(buf[..4].try_into().expect("4 bytes")).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
    buf.resize(len, 0);
    conn.read_exact(&mut buf[4..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next agent clears the store first, and one that still unpacked
    /// into it could install its layer with files missing.
    #[test]
    fn a_layers_unpacking_ends_with_its_agent() {
        let dir = std::env::temp_dir().join(format!("ctrs-orphan-layer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("layers")).unwrap();
        let paths = Paths { layers: dir.join("layers"), containers: dir.join("containers"), cgroup: dir.join("cgroup"), handed_over: false };
        let listener = std::os::unix::net::UnixListener::bind(dir.join("copies")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut host = std::os::unix::net::UnixStream::connect(dir.join("copies")).unwrap();
        host.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let mut begin = Vec::new();
        Msg::LayerBegin(ctrs_proto::LayerBegin { digest: &format!("sha256:{}", "ab".repeat(32)), media_type: "application/vnd.oci.image.layer.v1.tar", size: 1 << 20 }).encode(&mut begin);
        host.write_all(&begin).unwrap();
        host.write_all(&[0; 512]).unwrap();
        // SAFETY: the child is the agent: it forks one for the layer and ends.
        let agent = unsafe { libc::fork() };
        if agent == 0 {
            accept(&listener.into(), &[], &paths);
            // SAFETY: ends the child at once.
            unsafe { libc::_exit(0) };
        }
        // SAFETY: plain waitpid on the child just forked.
        unsafe { libc::waitpid(agent, std::ptr::null_mut(), 0) };
        // Closed, or reset for what the child had not read.
        let mut answer = Vec::new();
        let ended = host.read_to_end(&mut answer).map_err(|e| e.kind());
        assert!(matches!(ended, Ok(0) | Err(io::ErrorKind::ConnectionReset)), "it goes on without its agent: {ended:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Several layers with large zstd windows took so much memory that the
    /// kernel ended a container.
    #[test]
    fn what_serves_a_copy_is_ended_before_a_container() {
        let dir = std::env::temp_dir().join(format!("ctrs-copy-memory-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let paths = Paths { layers: dir.join("layers"), containers: dir.join("containers"), cgroup: dir.join("cgroup"), handed_over: false };
        sys::in_one_thread(std::time::Duration::from_secs(30), || {
            let listener = std::os::unix::net::UnixListener::bind(dir.join("copies")).unwrap();
            listener.set_nonblocking(true).unwrap();
            // It waits for what this asks, and ends with it.
            let _host = std::os::unix::net::UnixStream::connect(dir.join("copies")).unwrap();
            accept(&listener.into(), &[], &paths);
            let of = |pid: &str, field: &str| fs::read_to_string(format!("/proc/{pid}/{field}")).unwrap_or_default();
            let child = fs::read_dir("/proc").unwrap().flatten().filter_map(|e| e.file_name().into_string().ok()).find(|pid| {
                let stat = of(pid, "stat");
                stat.rsplit_once(") ").and_then(|(_, rest)| rest.split(' ').nth(1)) == Some(&std::process::id().to_string())
            });
            let child = child.expect("a child serves the connection");
            while of(&child, "oom_score_adj").trim() != "1000" {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        fs::remove_dir_all(&dir).unwrap();
    }

    /// On a connection of its own, as a layer streamed from the host is.
    #[test]
    fn a_layer_is_unpacked_from_the_macs_share() {
        let dir = std::env::temp_dir().join(format!("ctrs-fetch-layer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("layers")).unwrap();
        let paths = Paths { layers: dir.join("layers"), containers: dir.join("containers"), cgroup: dir.join("cgroup"), handed_over: false };
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(5);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        tar.append_data(&mut header, "hello", &b"world"[..]).unwrap();
        let tar = tar.into_inner().unwrap();
        fs::write(dir.join("blob"), &tar).unwrap();
        let digest = format!("sha256:{}", "ab".repeat(32));
        let fetch = |size| {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let path = dir.join("blob").display().to_string();
            let fetch = ctrs_proto::LayerFetch { path: &path, digest: &digest, media_type: "application/vnd.oci.image.layer.v1.tar", size };
            fetch_layer(&mut fs::File::from(OwnedFd::from(theirs)), &fetch, &paths).unwrap();
            let mut frame = Vec::new();
            read_frame(&mut fs::File::from(OwnedFd::from(ours)), &mut frame).unwrap();
            match ctrs_proto::decode(&frame).unwrap() {
                Msg::LayerStored(l) => Ok(l.unpacked_bytes),
                Msg::Error(e) => Err(e.to_owned()),
                other => panic!("{other:?}"),
            }
        };
        let size = tar.len() as u64;
        for wrong in [size - 1, size + 1] {
            assert_eq!(fetch(wrong), Err(format!("unpack {digest}: layer blob is {size} bytes, not {wrong}")));
            assert!(!super::super::layers::present(&paths.layers, &digest));
        }
        assert_eq!(fetch(size), Ok(5));
        assert_eq!(fs::read(super::super::layers::dir(&paths.layers, &digest).unwrap().join("hello")).unwrap(), b"world");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copied_out_members_are_named_as_mobys_rebase_names_them() {
        let dir = std::env::temp_dir().join(format!("ctrs-copy-names-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/f"), b"x").unwrap();
        let long = "n".repeat(120);
        fs::write(dir.join(&long), b"y").unwrap();
        let names = |top: &str| {
            let mut b = tar::Builder::new(Vec::new());
            append_tree(&mut b, &dir, std::path::Path::new(top), &mut Links::default()).unwrap();
            let data = b.into_inner().unwrap();
            let mut a = tar::Archive::new(&data[..]);
            a.entries().unwrap().map(|e| String::from_utf8_lossy(&e.unwrap().path_bytes()).into_owned()).collect::<Vec<_>>()
        };
        assert_eq!(names("/"), ["/".to_owned(), format!("/{long}"), "/sub/".into(), "/sub/f".into()]);
        assert_eq!(names("."), ["./".to_owned(), format!("./{long}"), "./sub/".into(), "./sub/f".into()]);
        assert_eq!(names("d"), ["d/".to_owned(), format!("d/{long}"), "d/sub/".into(), "d/sub/f".into()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn members_land_where_unpack_in_puts_them() {
        let dest = std::path::Path::new("/c/rootfs");
        let join = |p: &str| checked_join(dest, std::path::Path::new(p)).map(|p| p.display().to_string());
        assert_eq!(join("/run/secrets/token").unwrap(), "/c/rootfs/run/secrets/token");
        assert_eq!(join("./etc/./x").unwrap(), "/c/rootfs/etc/x");
        assert_eq!(join("a/b").unwrap(), "/c/rootfs/a/b");
        assert!(join("../escape").is_err());
        assert!(join("/a/../../escape").is_err());
    }

    #[test]
    fn chunks_end_at_the_empty_chunk_and_leave_the_rest() {
        let wire = [&3u32.to_le_bytes()[..], b"abc", &2u32.to_le_bytes(), b"de", &0u32.to_le_bytes(), b"after"].concat();
        let mut conn = &wire[..];
        let mut got = Vec::new();
        Chunks::new(&mut conn).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"abcde");
        assert_eq!(conn, b"after");
    }

    #[test]
    fn a_windowed_copy_sends_no_more_than_the_host_acknowledged() {
        use std::os::unix::net::UnixStream;
        let window = ctrs_proto::COPY_WINDOW as usize;
        let (guest, mut host) = UnixStream::pair().unwrap();
        let sender = std::thread::spawn(move || {
            let mut conn = fs::File::from(OwnedFd::from(guest));
            Sender::new(&mut conn, copy_flags::WINDOWED).write_all(&vec![7u8; window + 10])
        });
        let mut got = vec![0u8; window];
        host.read_exact(&mut got).unwrap();
        host.set_nonblocking(true).unwrap();
        let mut more = [0u8; 16];
        assert_eq!(host.read(&mut more).map_err(|e| e.kind()), Err(io::ErrorKind::WouldBlock), "nothing past the window before an acknowledgement");
        host.set_nonblocking(false).unwrap();
        host.write_all(&(window as u64).to_be_bytes()).unwrap();
        host.read_exact(&mut more[..10]).unwrap();
        sender.join().unwrap().unwrap();
        assert!(got.iter().chain(&more[..10]).all(|&b| b == 7));
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ctrs-copy-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// What `append_tree` archives of `dir`: (name, entry type, mode, link name).
    fn archived(dir: &std::path::Path) -> Vec<(String, tar::EntryType, u32, Option<String>)> {
        let mut b = tar::Builder::new(Vec::new());
        b.follow_symlinks(false);
        append_tree(&mut b, dir, std::path::Path::new("top"), &mut Links::default()).unwrap();
        let bytes = b.into_inner().unwrap();
        let mut a = tar::Archive::new(&bytes[..]);
        a.entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let link = e.link_name().unwrap().map(|l| l.display().to_string());
                (e.path().unwrap().display().to_string(), e.header().entry_type(), e.header().mode().unwrap(), link)
            })
            .collect()
    }

    #[test]
    fn archive_modes_are_permission_bits_alone() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("modes");
        fs::write(d.join("f"), "x").unwrap();
        fs::set_permissions(d.join("f"), fs::Permissions::from_mode(0o4750)).unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        fs::set_permissions(d.join("sub"), fs::Permissions::from_mode(0o1777)).unwrap();
        std::os::unix::fs::symlink("f", d.join("l")).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        let modes: Vec<(String, u32)> = archived(&d).into_iter().map(|(n, _, m, _)| (n, m)).collect();
        assert_eq!(modes, [("top/".into(), 0o755), ("top/f".into(), 0o4750), ("top/l".into(), 0o777), ("top/sub/".into(), 0o1777)]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hard_link_is_archived_once_then_linked_to() {
        let d = scratch("links");
        fs::write(d.join("a"), "x").unwrap();
        fs::hard_link(d.join("a"), d.join("b")).unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        fs::hard_link(d.join("a"), d.join("sub/c")).unwrap();
        let got: Vec<_> = archived(&d).into_iter().map(|(n, t, _, l)| (n, t, l)).collect();
        assert_eq!(
            got,
            [
                ("top/".into(), tar::EntryType::Directory, None),
                ("top/a".into(), tar::EntryType::Regular, None),
                ("top/b".into(), tar::EntryType::Link, Some("top/a".into())),
                ("top/sub/".into(), tar::EntryType::Directory, None),
                ("top/sub/c".into(), tar::EntryType::Link, Some("top/a".into())),
            ]
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// A log that grew while `docker cp` read it pushed every later member out
    /// of place, and one that was shortened took the next headers for its data.
    #[test]
    fn files_that_change_while_they_are_archived_leave_the_rest_in_place() {
        let d = scratch("changing");
        let mut b = tar::Builder::new(Vec::new());
        let mut links = Links::default();
        for (name, now) in [("grows", Some("0123456789 and more".repeat(100))), ("shrinks", Some("01".into())), ("goes", None), ("stays", Some("0123456789".into()))] {
            let path = d.join(name);
            fs::write(&path, "0123456789").unwrap();
            if name == "goes" {
                fs::hard_link(&path, d.join("other")).unwrap();
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            match now {
                Some(now) => fs::write(&path, now).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
            append_one(&mut b, &path, std::path::Path::new(name), &meta, &mut links).unwrap();
        }
        // Its other name was not archived, so this one is no link to it.
        let meta = {
            fs::hard_link(d.join("other"), d.join("third")).unwrap();
            fs::symlink_metadata(d.join("other")).unwrap()
        };
        append_one(&mut b, &d.join("other"), std::path::Path::new("other"), &meta, &mut links).unwrap();
        let bytes = b.into_inner().unwrap();
        let mut a = tar::Archive::new(&bytes[..]);
        let got: Vec<(String, String)> = a
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let mut data = String::new();
                e.read_to_string(&mut data).unwrap();
                (e.path().unwrap().display().to_string(), data)
            })
            .collect();
        let want = [("grows", "0123456789"), ("shrinks", "01\0\0\0\0\0\0\0\0"), ("stays", "0123456789"), ("other", "0123456789")];
        assert_eq!(got, want.map(|(n, d)| (n.to_owned(), d.to_owned())));
        let _ = fs::remove_dir_all(&d);
    }

    /// The archive ended as a whole one does, so what came before a failure
    /// passed for everything there was.
    #[test]
    fn an_archive_that_failed_has_no_end() {
        let end = [0u8; 1024];
        let mut whole = Vec::new();
        archive(&mut whole, |b| b.append(&tar::Header::new_gnu(), io::empty())).unwrap();
        assert!(whole.len() > end.len() && whole.ends_with(&end));
        let mut failed = Vec::new();
        let member = |b: &mut tar::Builder<&mut Vec<u8>>| {
            let mut h = tar::Header::new_gnu();
            h.set_size(3);
            h.set_cksum();
            b.append(&h, &b"abc"[..])?;
            Err(io::Error::other("the disk failed"))
        };
        assert_eq!(archive(&mut failed, member).unwrap_err().to_string(), "the disk failed");
        assert!(failed.len() == 1024 && !failed.ends_with(&end), "{} bytes", failed.len());
    }

    /// Unpacks `archive` into `dest` as a `docker cp` into a container does.
    fn copied_in(archive: &[u8], dest: &std::path::Path) {
        copied_in_as(archive, dest, 0, "").unwrap();
    }

    fn copied_in_as(archive: &[u8], dest: &std::path::Path, flags: u32, owner: &str) -> io::Result<()> {
        let wire = dest.with_extension("wire");
        fs::write(&wire, archive).unwrap();
        let mut conn = fs::OpenOptions::new().read(true).write(true).open(&wire).unwrap();
        let mut frame = Vec::new();
        ctrs_proto::encode_copy(&mut frame, copy_op::IN, "c1", dest.to_str().unwrap(), flags, &[] as &[&str], owner, &[] as &[&str]);
        let Ok(Msg::Copy(spec)) = ctrs_proto::decode(&frame) else { panic!() };
        let result = copy_in(&mut conn, &spec);
        let _ = fs::remove_file(&wire);
        result
    }

    /// One copy with the container `c1`, not running, as the agent's child
    /// serves it: what it answered.
    fn copy_with_stopped(paths: &Paths, op: u8, path: &str, mounts: &[String], archive: &[u8]) -> Vec<u8> {
        copy_while(&[], paths, op, path, mounts, archive)
    }

    fn copy_while(running: &[Running<'_>], paths: &Paths, op: u8, path: &str, mounts: &[String], archive: &[u8]) -> Vec<u8> {
        let (host, guest) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut frame = Vec::new();
        ctrs_proto::encode_copy(&mut frame, op, "c1", path, 0, &[format!("sha256:{}", "a".repeat(64))], "", mounts);
        // SAFETY: the child serves the copy and exits without returning.
        let child = unsafe { libc::fork() };
        if child == 0 {
            // As the agent does, whose working directory is the layer store.
            let served = std::env::set_current_dir(&paths.layers).and_then(|()| job(guest.into(), running, paths, std::os::unix::process::parent_id()));
            // SAFETY: ends the child at once.
            unsafe { libc::_exit(served.is_err().into()) };
        }
        drop(guest);
        let mut answer = Vec::new();
        (&host).write_all(&frame).unwrap();
        let _ = (&host).write_all(archive);
        host.shutdown(std::net::Shutdown::Write).unwrap();
        // One that refused may not have read the archive, which resets it.
        let _ = (&host).read_to_end(&mut answer);
        // SAFETY: plain waitpid on the child just forked.
        unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) };
        answer
    }

    /// The agent forks for a copy before it hears that the container has
    /// ended, or ends it before the copy looks: the copy was refused, and an
    /// export could have been an empty archive.
    #[test]
    fn a_copy_as_the_container_ends_is_one_from_a_stopped_one() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            assert!(std::env::var_os("CI").is_none(), "needs root for overlayfs");
            eprintln!("skipped: needs root for overlayfs");
            return;
        }
        let d = scratch("ending").canonicalize().unwrap();
        let paths = Paths { layers: d.join("layers"), containers: d.join("containers"), cgroup: d.join("cgroup"), handed_over: false };
        let layer = paths.layers.join("a".repeat(64));
        fs::create_dir_all(layer.join("data")).unwrap();
        fs::write(layer.join("data/seed"), "the image's").unwrap();
        fs::write(paths.layers.join(format!("{}.done", "a".repeat(64))), "").unwrap();
        fs::create_dir_all(paths.containers.join("c1/rootfs")).unwrap();
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        let pid = ended.id() as libc::pid_t;
        // SAFETY: waits for the child just started, without reaping it, and fills a siginfo_t here.
        assert_eq!(unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut std::mem::zeroed(), libc::WEXITED | libc::WNOWAIT) }, 0);
        for (op, path) in [(copy_op::OUT, "/data/seed"), (copy_op::EXPORT, "")] {
            let out = copy_while(&[("c1", pid, None)], &paths, op, path, &[], b"");
            assert!(out.windows(11).any(|w| w == b"the image's"), "op {op}: {}", String::from_utf8_lossy(&out));
        }

        // Its root is still mounted, or is again: a second mount would share
        // its writable layer.
        let rootfs = paths.containers.join("c1/rootfs");
        let at = sys::cstr(&rootfs).unwrap();
        // SAFETY: valid NUL-terminated strings; tmpfs takes no data here.
        assert_eq!(unsafe { libc::mount(c"tmpfs".as_ptr(), at.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()) }, 0, "{}", io::Error::last_os_error());
        let refused = copy_while(&[("c1", pid, None)], &paths, copy_op::OUT, "/data/seed", &[], b"");
        assert!(refused.windows(16).any(|w| w == b"is still mounted"), "{}", String::from_utf8_lossy(&refused));
        sys::umount(&rootfs).unwrap();

        // Another copy still writes to it.
        let upper = fs::File::open(paths.containers.join("c1/upper")).unwrap();
        upper.lock_shared().unwrap();
        std::thread::scope(|s| {
            let copy = s.spawn(|| copy_while(&[("c1", pid, None)], &paths, copy_op::OUT, "/data/seed", &[], b""));
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!copy.is_finished(), "two overlays over one writable layer");
            drop(upper);
            assert!(copy.join().unwrap().windows(11).any(|w| w == b"the image's"));
        });
        ended.wait().unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    /// `docker cp` to or from a volume of a container that is not running
    /// used the root below the volume: the copy said it worked, and the
    /// file was in no volume.
    #[test]
    fn a_stopped_containers_volumes_and_binds_take_part_in_a_copy() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            assert!(std::env::var_os("CI").is_none(), "needs root for overlayfs");
            eprintln!("skipped: needs root for overlayfs");
            return;
        }
        let d = scratch("stopped").canonicalize().unwrap();
        let paths = Paths { layers: d.join("layers"), containers: d.join("containers"), cgroup: d.join("cgroup"), handed_over: false };
        let layer = paths.layers.join("a".repeat(64));
        fs::create_dir_all(layer.join("data")).unwrap();
        fs::create_dir(layer.join("tmp")).unwrap();
        fs::write(layer.join("data/seed"), "the image's").unwrap();
        std::os::unix::fs::symlink("/data", layer.join("link")).unwrap();
        fs::write(paths.layers.join(format!("{}.done", "a".repeat(64))), "").unwrap();
        fs::create_dir(d.join("host")).unwrap();
        let volume = d.join("volumes/v/_data");
        let mounts = [
            format!("{}\t/data\tcreate,copyup", volume.display()),
            // Shared, with nothing to share it with here.
            format!("{}\t/host\trshared", d.join("host").display()),
            "\t/tmp\ttmpfs,size=64k".to_owned(),
        ];
        let archive = {
            let mut b = tar::Builder::new(Vec::new());
            let mut h = tar::Header::new_ustar();
            h.set_mode(0o644);
            h.set_size(8);
            b.append_data(&mut h, "file", &b"precious"[..]).unwrap();
            b.into_inner().unwrap()
        };
        let mut done = Vec::new();
        Msg::CopyDone.encode(&mut done);
        for path in ["/data", "/host", "/tmp"] {
            let answer = copy_with_stopped(&paths, copy_op::IN, if path == "/data" { "/link" } else { path }, &mounts, &archive);
            assert_eq!(String::from_utf8_lossy(&answer), String::from_utf8_lossy(&done), "{path}");
        }
        assert_eq!(fs::read_to_string(volume.join("file")).unwrap(), "precious");
        assert_eq!(fs::read_to_string(volume.join("seed")).unwrap(), "the image's", "a new volume is filled first, as at a start");
        assert_eq!(fs::read_to_string(d.join("host/file")).unwrap(), "precious");
        let upper = paths.containers.join("c1/upper");
        assert!(!upper.join("data/file").exists() && !upper.join("host/file").exists(), "nothing went below the mounts");
        assert!(upper.join("tmp/file").exists(), "a tmpfs is not there before the start");

        fs::write(volume.join("backup"), "of the volume").unwrap();
        let out = copy_with_stopped(&paths, copy_op::OUT, "/data/backup", &mounts, &[]);
        assert!(out.windows(13).any(|w| w == b"of the volume"), "{}", String::from_utf8_lossy(&out));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Before its container starts, which then finds nothing left to do, and
    /// as it would have done it.
    #[test]
    fn new_volumes_are_filled_apart_from_the_start() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            assert!(std::env::var_os("CI").is_none(), "needs root for overlayfs");
            eprintln!("skipped: needs root for overlayfs");
            return;
        }
        let d = scratch("fill-apart").canonicalize().unwrap();
        let paths = Paths { layers: d.join("layers"), containers: d.join("containers"), cgroup: d.join("cgroup"), handed_over: false };
        let layer = paths.layers.join("a".repeat(64));
        fs::create_dir_all(layer.join("data/sub")).unwrap();
        fs::write(layer.join("data/seed"), "the image's").unwrap();
        fs::write(layer.join("data/sub/deep"), "too").unwrap();
        fs::set_permissions(layer.join("data"), std::os::unix::fs::PermissionsExt::from_mode(0o1770)).unwrap();
        std::os::unix::fs::chown(layer.join("data"), Some(7), Some(8)).unwrap();
        std::os::unix::fs::symlink("/data", layer.join("link")).unwrap();
        fs::write(paths.layers.join(format!("{}.done", "a".repeat(64))), "").unwrap();
        let volume = |name: &str| d.join("volumes").join(name).join("_data");
        let lines: Vec<String> = [("top", "/link"), ("inner", "/data/sub"), ("nothing", "/absent/here"), ("used", "/data")].map(|(v, at)| format!("{}\t{at}\tcreate,copyup", volume(v).display())).into();
        let to_fill = |lines: &[String]| {
            let mut frame = Vec::new();
            ctrs_proto::encode_copy(&mut frame, copy_op::FILL, "c1", "", 0, &[""; 0], "", lines);
            let Ok(Msg::Copy(c)) = ctrs_proto::decode(&frame) else { panic!("{frame:?}") };
            container::volumes_to_fill(c.mounts)
        };
        fs::create_dir_all(volume("used")).unwrap();
        fs::write(volume("used").join("mine"), "").unwrap();
        assert!(to_fill(&lines[..1]) && !to_fill(&lines[3..]) && !to_fill(&["/etc\t/data\t".into(), "\t/tmp\ttmpfs".into()]));

        let mut done = Vec::new();
        Msg::Ack.encode(&mut done);
        assert_eq!(copy_with_stopped(&paths, copy_op::FILL, "", &lines, &[]), done);
        let of = |name: &str| {
            let mut names: Vec<String> = fs::read_dir(volume(name)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            let m = fs::metadata(volume(name)).unwrap();
            (names.join(" "), m.mode() & 0o7777, m.uid(), m.gid())
        };
        assert_eq!(of("top"), ("seed sub".into(), 0o1770, 7, 8));
        assert_eq!(of("inner"), ("deep".into(), 0o755, 0, 0));
        assert_eq!((of("nothing").0, of("used").0), (String::new(), "mine".into()));
        assert!(!to_fill(&lines[..2]), "the start would ask for it again");
        assert!(!paths.containers.join("c1/upper/absent/here").exists(), "the start makes the mount points");
        // The unmount of a writable overlay waits for the whole disk; each
        // mount of one leaves a directory in here.
        assert_eq!(fs::read_dir(paths.containers.join("c1/work")).unwrap().count(), 0, "it was mounted writable");

        // One that was cut short goes on.
        fs::write(volume("top").with_file_name(".filling"), "").unwrap();
        fs::remove_file(volume("top").join("seed")).unwrap();
        assert!(to_fill(&lines[..1]));
        assert_eq!(copy_with_stopped(&paths, copy_op::FILL, "", &lines[..1], &[]), done);
        assert_eq!((of("top").0.as_str(), to_fill(&lines[..1])), ("seed sub", false));
        fs::remove_dir_all(&d).unwrap();
    }

    /// An archive whose members name owners: a set-user-ID file, a hard
    /// link to it with owners of its own, a symlink, and ids only PAX holds.
    fn owned_archive() -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, kind: tar::EntryType, (uid, gid): (u64, u64), mode: u32, link: Option<&str>| {
            let mut h = tar::Header::new_ustar();
            h.set_entry_type(kind);
            h.set_mode(mode);
            h.set_size(0);
            h.set_mtime(1000);
            if uid > 0o7777777 {
                let pax = [("uid", uid.to_string()), ("gid", gid.to_string())];
                b.append_pax_extensions(pax.iter().map(|(k, v)| (*k, v.as_bytes()))).unwrap();
            } else {
                h.set_uid(uid);
                h.set_gid(gid);
            }
            match link {
                Some(to) => b.append_link(&mut h, name, to).unwrap(),
                None => b.append_data(&mut h, name, io::empty()).unwrap(),
            }
        };
        add("o", tar::EntryType::Directory, (502, 20), 0o755, None);
        add("o/f", tar::EntryType::Regular, (1001, 1002), 0o4755, None);
        add("o/l", tar::EntryType::Symlink, (1003, 1004), 0o777, Some("f"));
        add("o/h", tar::EntryType::Link, (1005, 1006), 0o644, Some("o/f"));
        add("o/big", tar::EntryType::Regular, (3_000_000, 3_000_001), 0o2644, None);
        b.into_inner().unwrap()
    }

    fn owners(d: &std::path::Path) -> Vec<(String, u32, u32, u32)> {
        use std::os::unix::fs::MetadataExt;
        ["o", "o/f", "o/l", "o/h", "o/big"]
            .iter()
            .map(|p| {
                let m = fs::symlink_metadata(d.join(p)).unwrap();
                (p.to_string(), m.uid(), m.gid(), m.mode() & 0o7777)
            })
            .collect()
    }

    #[test]
    fn unpacked_members_are_owned_as_their_headers_or_the_copy_user_say() {
        let o = |rows: [(&str, u32, u32, u32); 5]| rows.map(|(p, u, g, m)| (p.to_string(), u, g, m)).to_vec();
        let d = scratch("owners");
        copied_in_as(&owned_archive(), &d, copy_flags::KEEP_OWNERS, "").unwrap();
        // The hard link's header owns the inode it shares, and the change
        // of owner drops its set-user-ID bit, as on Docker.
        assert_eq!(owners(&d), o([("o", 502, 20, 0o755), ("o/f", 1005, 1006, 0o755), ("o/l", 1003, 1004, 0o777), ("o/h", 1005, 1006, 0o755), ("o/big", 3_000_000, 3_000_001, 0o2644)]));
        let _ = fs::remove_dir_all(&d);
        let d = scratch("owners-user");
        copied_in_as(&owned_archive(), &d, copy_flags::KEEP_OWNERS, "1234:5678").unwrap();
        assert_eq!(owners(&d), o([("o", 1234, 5678, 0o755), ("o/f", 1234, 5678, 0o755), ("o/l", 1234, 5678, 0o777), ("o/h", 1234, 5678, 0o755), ("o/big", 1234, 5678, 0o2644)]));
        let _ = fs::remove_dir_all(&d);
        let d = scratch("owners-root");
        copied_in_as(&owned_archive(), &d, 0, "").unwrap();
        assert_eq!(owners(&d), o([("o", 0, 0, 0o755), ("o/f", 0, 0, 0o4755), ("o/l", 0, 0, 0o777), ("o/h", 0, 0, 0o4755), ("o/big", 0, 0, 0o2644)]));
        let err = copied_in_as(&owned_archive(), &d, copy_flags::KEEP_OWNERS, "ctrs-no-such-user:1").unwrap_err();
        assert_eq!(err.to_string(), "failed to look up user \"ctrs-no-such-user\" in container: no matching entries in passwd file");
        let err = copied_in_as(&owned_archive(), &d, copy_flags::KEEP_OWNERS, "1:ctrs-no-such-group").unwrap_err();
        assert_eq!(err.to_string(), "failed to look up group \"ctrs-no-such-group\" in container: no matching entries in group file");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unpacked_members_keep_their_times_directories_too() {
        use std::os::unix::fs::MetadataExt;
        let d = scratch("times");
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, kind: tar::EntryType, mtime: u64, link: Option<&str>| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.set_mode(if kind.is_dir() { 0o755 } else { 0o644 });
            h.set_mtime(mtime);
            h.set_size(0);
            match link {
                Some(to) => b.append_link(&mut h, name, to).unwrap(),
                None => b.append_data(&mut h, name, io::empty()).unwrap(),
            }
        };
        add(".", tar::EntryType::Directory, 900, None);
        add("t", tar::EntryType::Directory, 1000, None);
        add("t/sub", tar::EntryType::Directory, 1100, None);
        add("t/zero", tar::EntryType::Regular, 0, None);
        add("t/f", tar::EntryType::Regular, 1200, None);
        add("t/h", tar::EntryType::Link, 1250, Some("t/f"));
        add("t/l", tar::EntryType::Symlink, 1300, Some("f"));
        add("t/sub/g", tar::EntryType::Regular, 1400, None);
        let bytes = b.into_inner().unwrap();
        let before = fs::metadata(&d).unwrap().mtime();
        copied_in(&bytes, &d);
        let times = |p: &str| {
            let m = fs::symlink_metadata(d.join(p)).unwrap();
            (m.mtime(), m.atime())
        };
        assert_eq!(times("t"), (1000, 1000));
        assert_eq!(times("t/sub"), (1100, 1100));
        assert_eq!(times("t/zero"), (0, 0));
        assert_eq!(times("t/f"), (1200, 1200));
        assert_eq!(times("t/l"), (1300, 1300));
        assert_eq!(fs::metadata(d.join("t/h")).unwrap().ino(), fs::metadata(d.join("t/f")).unwrap().ino());
        assert!(fs::metadata(&d).unwrap().mtime() >= before, "the destination keeps its own times");
        let _ = fs::remove_dir_all(&d);
    }

    /// `git archive HEAD | docker cp - app:/src` failed, as did copying a
    /// tree with hard links (pnpm's node_modules) for the second time or one
    /// to a symlink, and a named pipe arrived as an empty file.
    #[test]
    fn members_that_are_no_files_are_unpacked_as_what_they_are() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("kinds");
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, kind: tar::EntryType, link: Option<&str>, data: &[u8]| {
            let mut h = tar::Header::new_ustar();
            h.set_entry_type(kind);
            h.set_mode(0o640);
            h.set_mtime(5);
            h.set_size(data.len() as u64);
            match link {
                Some(to) => b.append_link(&mut h, name, to).unwrap(),
                None => b.append_data(&mut h, name, data).unwrap(),
            }
        };
        add("pax_global_header", tar::EntryType::XGlobalHeader, None, b"52 comment=0123456789012345678901234567890123456789\n");
        add("t/f", tar::EntryType::Regular, None, b"data");
        add("t/h", tar::EntryType::Link, Some("t/f"), b"");
        add("t/nowhere", tar::EntryType::Symlink, Some("gone"), b"");
        add("t/same", tar::EntryType::Link, Some("t/nowhere"), b"");
        add("t/pipe", tar::EntryType::Fifo, None, b"");
        // What GNU tar and Docker write for a time that is no whole second.
        add("PaxHeaders/late", tar::EntryType::XHeader, None, b"26 mtime=1700000000.25001\n");
        add("t/late", tar::EntryType::Regular, None, b"");
        let bytes = b.into_inner().unwrap();
        for _ in 0..2 {
            copied_in(&bytes, &d);
            let meta = |p: &str| fs::symlink_metadata(d.join("t").join(p)).unwrap();
            assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "the archive's own comment is no file");
            assert_eq!((meta("h").ino(), meta("h").nlink()), (meta("f").ino(), 2));
            assert_eq!(fs::read_link(d.join("t/same")).unwrap(), std::path::Path::new("gone"));
            assert_eq!(meta("same").ino(), meta("nowhere").ino());
            let pipe = meta("pipe");
            assert!(pipe.file_type().is_fifo() && pipe.permissions().mode() & 0o7777 == 0o640 && pipe.mtime() == 5, "{pipe:?}");
            assert_eq!((meta("late").mtime(), meta("late").mtime_nsec()), (1_700_000_000, 250_010_000));
        }
        // A directory is no link's to replace, here or in Docker's command line.
        fs::remove_file(d.join("t/h")).unwrap();
        fs::create_dir(d.join("t/h")).unwrap();
        assert!(copied_in_as(&bytes, &d, 0, "").is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    /// A commit wrote a name that is no UTF-8 with other characters in it, so
    /// a file deleted in the container was back in its image.
    #[test]
    fn a_deleted_file_is_named_in_the_layer_as_it_was() {
        use std::os::unix::ffi::OsStrExt;
        let name = |bytes| std::path::Path::new(std::ffi::OsStr::from_bytes(bytes));
        assert_eq!(whiteout_of(name(b"etc/caf\xe9")), name(b"etc/.wh.caf\xe9"));
    }

    /// The file capabilities an entry carries, as the archive records them.
    fn archived_xattrs(bytes: &[u8], wanted: &str) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for entry in tar::Archive::new(bytes).entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path_bytes() != wanted.as_bytes() {
                continue;
            }
            let Some(exts) = entry.pax_extensions().unwrap() else { continue };
            for e in exts.flatten() {
                out.push((String::from_utf8_lossy(e.key_bytes()).into_owned(), e.value_bytes().to_vec()));
            }
        }
        out
    }

    /// A committed layer is this writer's output, and moby's tar writer puts
    /// the file capability in it as `SCHILY.xattr.security.capability`
    /// (`ReadSecurityXattrToTarHeader`, go-archive v0.2.0 archive.go:226):
    /// without it a commit's image loses the capabilities the container's
    /// files had. `security.capability` is root-only, as CI runs.
    #[test]
    fn a_file_capability_reaches_the_archive_as_a_pax_xattr() {
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        let dir = std::env::temp_dir().join(format!("ctrs-copy-caps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plain"), b"x").unwrap();
        fs::write(dir.join("bindpy"), b"#!/bin/sh\n").unwrap();
        // VFS_CAP_REVISION_2 with VFS_CAP_FLAGS_EFFECTIVE, CAP_NET_BIND_SERVICE
        // (bit 10) permitted and effective.
        let cap = vec![1, 0, 0, 2, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        if root {
            let c = sys::cstr(dir.join("bindpy")).unwrap();
            // SAFETY: valid path, name, buffer and length.
            let n = unsafe { libc::lsetxattr(c.as_ptr(), c"security.capability".as_ptr(), cap.as_ptr().cast(), cap.len(), 0) };
            assert_eq!(n, 0, "setcap: {}", io::Error::last_os_error());
        }
        let mut b = tar::Builder::new(Vec::new());
        append_tree(&mut b, &dir, std::path::Path::new("d"), &mut Links::default()).unwrap();
        let bytes = b.into_inner().unwrap();
        assert_eq!(archived_xattrs(&bytes, "d/plain"), [], "an entry without a capability gets no record");
        if root {
            assert_eq!(archived_xattrs(&bytes, "d/bindpy"), [("SCHILY.xattr.security.capability".to_owned(), cap)]);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A v3 capability names the user namespace the archive was built in by
    /// its root id, so moby writes it as v2's 20 bytes.
    #[test]
    fn a_revision_3_capability_is_written_as_revision_2() {
        let mut v3 = vec![1, 0, 0, 3, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        v3.extend_from_slice(&1000u32.to_le_bytes());
        let v2 = capability_v2(v3.clone());
        assert_eq!(v2.len(), 20);
        assert_eq!(v2[..4], [1, 0, 0, 2]);
        assert_eq!(capability_v2(v2.clone()), v2, "a v2 blob is already what moby writes");
        let short = vec![1, 0, 0];
        assert_eq!(capability_v2(short.clone()), short, "too short to read the revision from");
    }

    #[test]
    fn chunks_cut_short_are_an_error() {
        let wire = [&5u32.to_le_bytes()[..], b"ab"].concat();
        let err = Chunks::new(&wire[..]).read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// CTRS-262: the host is answered once the layers it does not name are
    /// out of the store, and the connection closes once their files are gone.
    #[test]
    fn a_layer_collection_answers_then_closes_when_the_files_are_gone() {
        let root = std::env::temp_dir().join(format!("ctrs-collect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut paths = Paths { layers: root.join("layers"), containers: root.join("containers"), cgroup: root.join("cgroup"), handed_over: true };
        let (kept, unused) = ("a".repeat(64), "b".repeat(64));
        for layer in [&kept, &unused] {
            fs::create_dir_all(paths.layers.join(layer).join("bin")).unwrap();
            fs::write(paths.layers.join(layer).join("bin/app"), "app").unwrap();
            fs::write(paths.layers.join(format!("{layer}.done")), "").unwrap();
        }
        let ask = |paths: &Paths| {
            let (ours, mut host) = std::os::unix::net::UnixStream::pair().unwrap();
            let mut frame = Vec::new();
            ctrs_proto::encode_collect_layers(&mut frame, &[format!("sha256:{kept}")]);
            let Ok(Msg::CollectLayers(keep)) = ctrs_proto::decode(&frame) else { panic!("not a collection") };
            super::collect_layers(&mut fs::File::from(OwnedFd::from(ours)), keep, paths).unwrap();
            let mut answer = Vec::new();
            host.read_to_end(&mut answer).unwrap();
            answer
        };
        // Data handed over by hand keeps them all (CTRS-265).
        assert!(matches!(ctrs_proto::decode(&ask(&paths)), Ok(Msg::Ack)));
        assert_eq!(fs::read_dir(&paths.layers).unwrap().count(), 4);
        paths.handed_over = false;
        assert!(matches!(ctrs_proto::decode(&ask(&paths)), Ok(Msg::Ack)));
        let mut left: Vec<_> = fs::read_dir(&paths.layers).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, [kept.clone(), format!("{kept}.done")]);

        let gone = Paths { layers: root.join("no-store"), ..paths };
        assert!(matches!(ctrs_proto::decode(&ask(&gone)), Ok(Msg::Error(_))));
        fs::remove_dir_all(&root).unwrap();
    }
}
