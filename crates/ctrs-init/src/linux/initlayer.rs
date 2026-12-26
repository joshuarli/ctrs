//! A container's init layer, as Docker makes it (moby `daemon/initlayer`
//! `Setup`): the mount points every container gets, in a layer of their own
//! between the image and the writable layer. `docker diff`, commit and
//! SizeRw read the writable layer alone, so they never see these; `docker
//! export` reads the whole root, so it does.

use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::{inroot, sys};

/// The init layer's directory in a container's directory.
pub const DIR: &str = "init";

enum Entry {
    Dir,
    /// Empty, mode 0755, in place of what the image has there.
    File,
    Link(&'static str),
}

/// Relative to the container root.
const ENTRIES: [(&str, Entry); 10] = [
    ("dev/pts", Entry::Dir),
    ("dev/shm", Entry::Dir),
    ("proc", Entry::Dir),
    ("sys", Entry::Dir),
    (".dockerenv", Entry::File),
    ("etc/resolv.conf", Entry::File),
    ("etc/hosts", Entry::File),
    ("etc/hostname", Entry::File),
    ("dev/console", Entry::File),
    ("etc/mtab", Entry::Link("/proc/mounts")),
];

/// The init layer of the container whose directory is `base`, made over
/// `lower` (the image's layers as overlayfs's `lowerdir` lists them) if it
/// is not there yet. None for a container whose writable layer was made
/// before init layers were, which keeps its root as it was. `dirs` are the
/// directories whose metadata the image's layers don't show rightly
/// ([`super::layers::unnamed_dirs`]), which the init layer gives them.
pub fn ensure(base: &Path, lower: &str, dirs: impl FnOnce() -> io::Result<Vec<(PathBuf, fs::Metadata)>>) -> io::Result<Option<PathBuf>> {
    let init = base.join(DIR);
    if init.is_dir() {
        return Ok(Some(init));
    }
    if base.join("upper").exists() {
        return Ok(None);
    }
    fs::create_dir_all(base)?;
    let pid = std::process::id();
    let (made, work, at) = (base.join(format!("{DIR}.{pid}")), base.join(format!("{DIR}-work.{pid}")), base.join(format!("{DIR}-mount.{pid}")));
    remove_leftover(&made)?;
    remove_leftover(&work)?;
    remove_mount_point(&at)?;
    let result = dirs().and_then(|dirs| make(&made, &work, &at, lower, &dirs));
    let cleaned = remove_mount_point(&at).and(remove_leftover(&work));
    if let Err(e) = result.and(cleaned) {
        let _ = fs::remove_dir_all(&made);
        return Err(e);
    }
    match fs::rename(&made, &init) {
        Ok(()) => Ok(Some(init)),
        Err(e) => {
            let _ = fs::remove_dir_all(&made);
            if init.is_dir() { Ok(Some(init)) } else { Err(e) }
        }
    }
}

fn remove_leftover(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn remove_mount_point(dir: &Path) -> io::Result<()> {
    match fs::remove_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Fills `made` as the upper layer of an overlay of the image at `at`, so
/// what the layer replaces is hidden, and its parents keep the image's
/// owners and modes.
fn make(made: &Path, work: &Path, at: &Path, lower: &str, dirs: &[(PathBuf, fs::Metadata)]) -> io::Result<()> {
    fs::create_dir(made)?;
    if lower.is_empty() {
        return setup(made);
    }
    fs::create_dir(work)?;
    fs::create_dir(at)?;
    let opts = format!("lowerdir={lower},upperdir={},workdir={}", made.display(), work.display());
    sys::mount(c"overlay", &sys::cstr(at)?, c"overlay", 0, Some(&std::ffi::CString::new(opts)?))?;
    let filled = give(at, dirs).and_then(|()| setup(at));
    filled.and(sys::umount(at))
}

/// Gives each of `dirs` its owner, mode and time in the root `root`. One in
/// another comes first, as the outer one's time is to stay.
fn give(root: &Path, dirs: &[(PathBuf, fs::Metadata)]) -> io::Result<()> {
    let tree = inroot::open_root(root)?;
    for (path, meta) in dirs.iter().rev() {
        let dir = match inroot::open_dir(tree.as_fd(), path) {
            Ok(dir) => dir,
            // A layer above has something else in its place.
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
            Err(e) => return Err(e),
        };
        let at = format!("/proc/self/fd/{}", dir.as_raw_fd());
        std::os::unix::fs::chown(&at, Some(meta.uid()), Some(meta.gid()))?;
        fs::set_permissions(&at, meta.permissions())?;
        fs::File::open(&at)?.set_times(fs::FileTimes::new().set_accessed(meta.accessed()?).set_modified(meta.modified()?))?;
    }
    Ok(())
}

/// Docker's `Setup` in the root `root`: each entry's path is unlinked
/// component by component (which leaves directories), and what is then
/// missing is made, its missing parents as directories of mode 0755.
fn setup(root: &Path) -> io::Result<()> {
    for (path, entry) in &ENTRIES {
        let mut prefix = PathBuf::new();
        for part in path.split('/') {
            prefix.push(part);
            // Fails on a directory, which stays, as with Docker's unlink.
            let _ = fs::remove_file(root.join(&prefix));
        }
        let target = root.join(path);
        match fs::metadata(&target) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Some(parent) = Path::new(path).parent() {
            make_dirs(root, parent)?;
        }
        match entry {
            Entry::Dir => make_dirs(root, Path::new(path))?,
            Entry::File => {
                fs::OpenOptions::new().write(true).create_new(true).mode(0o755).open(&target)?;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
            }
            Entry::Link(to) => std::os::unix::fs::symlink(to, &target)?,
        }
    }
    Ok(())
}

fn make_dirs(root: &Path, rel: &Path) -> io::Result<()> {
    let mut at = root.to_path_buf();
    for part in rel.components() {
        at.push(part);
        match fs::create_dir(&at) {
            Ok(()) => fs::set_permissions(&at, fs::Permissions::from_mode(0o755))?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_dirs() -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
        Ok(Vec::new())
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ctrs-initlayer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    /// The layer Docker makes over an image that has some of the mount
    /// points (alpine's `/etc/hosts`, `/etc/mtab` and `/etc`) and lacks the
    /// rest: what the image has is replaced, parents keep its modes. Needs
    /// root for overlayfs.
    #[test]
    fn the_init_layer_is_dockers_over_the_image() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for overlayfs");
            return;
        }
        let root = scratch("image");
        let (image, base) = (root.join("image"), root.join("container"));
        fs::create_dir_all(image.join("etc")).unwrap();
        fs::set_permissions(image.join("etc"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(image.join("etc/hosts"), "127.0.0.1 image\n").unwrap();
        fs::set_permissions(image.join("etc/hosts"), fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink("../proc/mounts", image.join("etc/mtab")).unwrap();
        let init = ensure(&base, image.to_str().unwrap(), no_dirs).unwrap().expect("a new container gets one");
        assert_eq!(init, base.join(DIR));
        for file in [".dockerenv", "etc/resolv.conf", "etc/hosts", "etc/hostname", "dev/console"] {
            let m = fs::symlink_metadata(init.join(file)).unwrap();
            assert!(m.is_file() && m.len() == 0, "{file} is an empty file");
            assert_eq!(mode(&init.join(file)), 0o755, "{file}");
        }
        for dir in ["dev", "dev/pts", "dev/shm", "proc", "sys"] {
            assert!(fs::symlink_metadata(init.join(dir)).unwrap().is_dir(), "{dir}");
            assert_eq!(mode(&init.join(dir)), 0o755, "{dir}");
        }
        assert_eq!(fs::read_link(init.join("etc/mtab")).unwrap(), Path::new("/proc/mounts"));
        assert_eq!(mode(&init.join("etc")), 0o750, "a parent the image has keeps its mode");
        assert_eq!(fs::read(image.join("etc/hosts")).unwrap(), b"127.0.0.1 image\n", "the image is never written");
        let names = |d: &Path| fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names(&base), [DIR.to_owned()].into(), "nothing else is left in the container's directory");
        assert_eq!(ensure(&base, image.to_str().unwrap(), no_dirs).unwrap(), Some(init), "made once");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_container_made_before_init_layers_keeps_its_root() {
        let base = scratch("legacy");
        fs::create_dir(base.join("upper")).unwrap();
        assert_eq!(ensure(&base, "", no_dirs).unwrap(), None);
        assert!(!base.join(DIR).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn an_image_with_no_layers_gets_the_layer_alone() {
        let base = scratch("empty");
        let init = ensure(&base, "", no_dirs).unwrap().unwrap();
        assert_eq!(fs::read_link(init.join("etc/mtab")).unwrap(), Path::new("/proc/mounts"));
        assert!(init.join("dev/pts").is_dir());
        let _ = fs::remove_dir_all(&base);
    }

    /// Bazel and others write a layer of files without entries for their
    /// directories: `/tmp` was then 0755, and a user's home root's. Needs root
    /// for overlayfs.
    #[test]
    fn directories_a_layer_does_not_name_keep_what_a_layer_below_gives_them() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for overlayfs");
            return;
        }
        use super::super::layers;
        const DIR: tar::EntryType = tar::EntryType::Directory;
        const FILE: tar::EntryType = tar::EntryType::Regular;
        const LINK: tar::EntryType = tar::EntryType::Symlink;
        let root = scratch("unnamed");
        let store = root.join("layers");
        fs::create_dir(&store).unwrap();
        let install = |digest: &str, entries: &[(&str, tar::EntryType, u32, u64)]| {
            let mut b = tar::Builder::new(Vec::new());
            for &(name, kind, mode, owner) in entries {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(kind);
                h.set_size(0);
                h.set_mode(mode);
                h.set_uid(owner);
                h.set_gid(owner);
                h.set_mtime(1);
                if kind == LINK { b.append_link(&mut h, name, "usr/lib").unwrap() } else { b.append_data(&mut h, name, &[][..]).unwrap() }
            }
            let blob = b.into_inner().unwrap();
            layers::receive(&mut &blob[..], &ctrs_proto::LayerBegin { digest, media_type: "application/vnd.oci.image.layer.v1.tar", size: blob.len() as u64 }, &store).unwrap();
        };
        let digests = ["3", "2", "1"].map(|n| n.repeat(64));
        let [top, middle, bottom] = digests.each_ref().map(String::as_str);
        install(bottom, &[("tmp", DIR, 0o1777, 0), ("home", DIR, 0o751, 0), ("home/user", DIR, 0o700, 1000), ("opt", DIR, 0o700, 0), ("srv", DIR, 0o700, 0), ("usr/lib", DIR, 0o711, 0), ("lib", LINK, 0o777, 0)]);
        install(middle, &[("./tmp/a", FILE, 0o644, 0), ("home/user/.config/b", FILE, 0o600, 1000), ("opt", DIR, 0o750, 0), ("srv/.wh.gone", FILE, 0, 0), ("new/c", FILE, 0o644, 0)]);
        install(top, &[("tmp/d", FILE, 0o644, 0), ("opt/e", FILE, 0o644, 0), ("lib/f", FILE, 0o644, 0), ("late/g", FILE, 0o644, 0), ("late", DIR, 0o700, 5)]);
        let lower = digests.each_ref().map(|d| store.join(d).display().to_string()).join(":");
        ensure(&root.join("container"), &lower, || layers::unnamed_dirs(&store, &[top, middle, bottom])).unwrap();
        let (at, work) = (root.join("at"), root.join("work"));
        for d in [&at, &work] {
            fs::create_dir(d).unwrap();
        }
        let opts = format!("lowerdir={}:{lower}", root.join("container/init").display());
        sys::mount(c"overlay", &sys::cstr(&at).unwrap(), c"overlay", 0, Some(&std::ffi::CString::new(opts).unwrap())).unwrap();
        let shown = |dir: &str| {
            let m = fs::symlink_metadata(at.join(dir)).unwrap();
            assert!(m.is_dir(), "{dir}");
            (dir.to_owned(), m.mode() & 0o7777, m.uid(), m.gid())
        };
        let got = ["tmp", "home", "home/user", "home/user/.config", "opt", "srv", "new", "late", "lib"].map(shown);
        sys::umount(&at).unwrap();
        let _ = fs::remove_dir_all(&root);
        let want = [
            ("tmp", 0o1777, 0),
            ("home", 0o751, 0),
            ("home/user", 0o700, 1000),
            ("home/user/.config", 0o755, 0),
            ("opt", 0o750, 0),
            ("srv", 0o700, 0),
            ("new", 0o755, 0),
            ("late", 0o700, 5),
            ("lib", 0o755, 0),
        ];
        assert_eq!(got, want.map(|(dir, mode, owner)| (dir.to_owned(), mode, owner, owner)));
    }
}
