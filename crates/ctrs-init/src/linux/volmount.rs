//! Volumes with the local driver's options (`type=nfs`, `type=tmpfs`,
//! `type=none,o=bind`, `type=cifs`): the guest mounts the device at the
//! volume's own path the first time a container starts with it, as Docker's
//! local driver does, and the container binds that path in like any other
//! volume. The mount stays until the volume is removed or the VM stops.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs;
use std::io;
use std::path::Path;

/// Where volumes live; nothing outside it is ever mounted over.
const ROOT: &str = "/var/lib/ctrs/volumes/";

/// Where containers' image mounts are stacked.
pub const IMAGES: &str = "/run/ctrs/image-mounts/";

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_owned())
}

/// Whether `path` is a mount point in this mount namespace. An error leaves
/// that open, as with no descriptor left to look: nothing may be deleted there.
pub fn mounted(path: &str) -> io::Result<bool> {
    mounts_at(path).map(|n| n > 0)
}

/// How many mounts are at `path`, one on top of another.
fn mounts_at(path: &str) -> io::Result<usize> {
    let info = super::sys::read_text("/proc/self/mountinfo").map_err(|e| io::Error::new(e.kind(), format!("/proc/self/mountinfo: {e}")))?;
    Ok(info.lines().filter(|l| l.split(' ').nth(4) == Some(path)).count())
}

/// Mounts the volume at `path` unless something already is: `kind` is the
/// filesystem (`none` for a bind), `flags_hex` and `data` are `o` split as
/// mount(2) takes it. Errors read as Docker's.
pub fn ensure(path: &str, kind: &str, device: &str, flags_hex: &str, data: &str) -> io::Result<()> {
    if !path.starts_with(ROOT) || path.split('/').any(|c| c == "..") {
        return Err(invalid("volume mount outside the volume store"));
    }
    if mounted(path)? {
        return Ok(());
    }
    let flags = u64::from_str_radix(flags_hex, 16).map_err(|_| invalid("bad volume mount flags"))? as libc::c_ulong;
    let fail = |msg: String| io::Error::other(format!("error while mounting volume '{path}': {msg}"));
    if kind.starts_with("nfs") {
        // The daemon resolved the server; one it could not is reported here,
        // at start, as Docker does.
        if let Some(addr) = data.split(',').find_map(|w| w.strip_prefix("addr="))
            && addr.parse::<std::net::IpAddr>().is_err()
        {
            return Err(fail(format!("error resolving passed in network volume address: lookup {addr}: no such host")));
        }
    }
    let bind = flags & libc::MS_BIND != 0;
    let c = |s: &str| CString::new(s).map_err(|_| invalid("volume option contains NUL"));
    let (src, target, fstype) = (c(device)?, c(path)?, c(if bind { "none" } else { kind })?);
    let data_c = c(data)?;
    let mount = |flags: libc::c_ulong, data: Option<&CString>| {
        // SAFETY: valid NUL-terminated strings, or null for no data.
        let r = unsafe { libc::mount(src.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, data.map_or(std::ptr::null(), |d| d.as_ptr().cast())) };
        if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    };
    let result = if bind {
        // A bind takes no other flags at first; read-only is a remount.
        mount(flags & (libc::MS_BIND | libc::MS_REC), None).and_then(|()| {
            if flags & libc::MS_RDONLY != 0 { mount(libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | (flags & libc::MS_REC), None) } else { Ok(()) }
        })
    } else {
        mount(flags, (!data.is_empty()).then_some(&data_c))
    };
    result.map_err(|e| {
        // As Docker's mount error: `mount src:target, flags: 0x…, data: …: errno`,
        // with any password hidden.
        let mut msg = format!("failed to mount local volume: mount {device}:{path}");
        if flags != 0 {
            msg.push_str(&format!(", flags: 0x{flags:x}"));
        }
        if !data.is_empty() {
            msg.push_str(&format!(", data: {}", hide_password(data)));
        }
        msg.push_str(&format!(": {}", super::hostopts::errno_text(&e)));
        io::Error::new(e.kind(), format!("error while mounting volume '{path}': {msg}"))
    })
}

fn hide_password(data: &str) -> String {
    data.split(',').map(|w| if w.starts_with("password=") { "password=********" } else { w }).collect::<Vec<_>>().join(",")
}

/// The read-only overlays containers bind in for `--mount type=image`, in
/// `store`, and the containers started with each. An overlay stays while a
/// container started with it remains, stopped ones too, and goes with the
/// last of them, as Docker unmounts an image mount's layer when it removes
/// the container.
#[derive(Debug)]
pub struct ImageMounts {
    store: String,
    users: BTreeMap<String, BTreeSet<String>>,
}

impl ImageMounts {
    /// The image mounts under `store`, a directory path that ends in `/`;
    /// nothing outside it is ever mounted over.
    pub fn new(store: &str) -> ImageMounts {
        ImageMounts { store: store.to_owned(), users: BTreeMap::new() }
    }

    /// Stacks an image's unpacked layers, read-only, at `path` for the
    /// container `id`, as Docker's read-only layer made from an image is:
    /// once, for every container started with it. `digests` are the
    /// image's layer digests as the image lists them, the bottom first, `,`
    /// between.
    pub fn mount(&mut self, id: &str, layer_store: &Path, path: &str, digests: &str) -> io::Result<()> {
        if !path.starts_with(&self.store) || path.split('/').any(|c| c == "..") {
            return Err(invalid("image mount outside the image mount store"));
        }
        if !mounted(path)? {
            self.stack(layer_store, path, digests)?;
        }
        self.users.entry(path.to_owned()).or_default().insert(id.to_owned());
        Ok(())
    }

    fn stack(&self, layer_store: &Path, path: &str, digests: &str) -> io::Result<()> {
        // An image can hold the same layer twice, and the store keeps it once:
        // overlayfs refuses a directory listed twice, with ELOOP.
        let mut lower: Vec<String> = Vec::new();
        for digest in digests.rsplit(',').filter(|d| !d.is_empty()) {
            if !super::layers::present(layer_store, digest) {
                return Err(io::Error::new(io::ErrorKind::NotFound, format!("layer {digest} is not unpacked")));
            }
            let dir = super::layers::dir(layer_store, digest)?.display().to_string();
            if !lower.contains(&dir) {
                lower.push(dir);
            }
        }
        fs::create_dir_all(path)?;
        // An image without layers mounts as the empty directory it is.
        if lower.is_empty() {
            return Ok(());
        }
        // overlayfs wants an upper directory or two lower ones, and an empty
        // directory below a single layer hides nothing.
        if lower.len() == 1 {
            let empty = format!("{}empty", self.store);
            fs::create_dir_all(&empty)?;
            lower.push(empty);
        }
        super::overlay::mount(&lower.join(":"), None, Path::new(path))
            .map_err(|e| io::Error::new(e.kind(), format!("error while mounting image at '{path}': mount overlay:{path}: {}", super::hostopts::errno_text(&e))))
    }

    /// The container `id` is gone: each overlay no other container was
    /// started with is unmounted.
    pub fn removed(&mut self, id: &str) {
        self.retain(|user| user != id);
    }

    /// Every container `keep` refuses is gone, as [`ImageMounts::removed`].
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.users.retain(|path, users| {
            users.retain(|id| keep(id));
            if users.is_empty() && !unmount_here(path) {
                eprintln!("ctrs-init: image mount {path} is still mounted");
            }
            !users.is_empty()
        });
    }

    /// Unmounts every overlay in the store, whoever it was stacked for.
    pub fn release_all(&mut self) {
        self.users.clear();
        let Ok(info) = super::sys::read_text("/proc/self/mountinfo") else { return };
        let stacked: BTreeSet<&str> = info.lines().filter_map(|l| l.split(' ').nth(4)).filter(|p| p.starts_with(&self.store)).collect();
        for path in stacked {
            if !unmount_here(path) {
                eprintln!("ctrs-init: image mount {path} is still mounted");
            }
        }
    }
}

/// Unmounts whatever is mounted at a volume's path before its data is
/// deleted, so removing a volume never deletes the NFS export or the host
/// folder behind it. False if something is still mounted there, or may be. The last
/// unmount of an export saves what was written to it, and waits for a server
/// that is gone: a forked child does it, and the name is free before that.
pub fn release(path: &str) -> bool {
    release_with(path, || {
        let _ = super::sys::umount_lazy(Path::new(path));
    })
}

/// [`release`], with `unmount` run in each child. It takes off one mount and
/// no more: the name may be another volume's by the time that it returns.
fn release_with(path: &str, unmount: impl Fn()) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    for _ in 0..16 {
        let before = match mounts_at(path) {
            Ok(0) => return true,
            Ok(before) => before,
            Err(_) => return false,
        };
        let gone = || mounts_at(path).is_ok_and(|now| now < before);
        // SAFETY: the child only unmounts and exits.
        let child = match unsafe { super::sys::fork() } {
            Ok(0) => {
                super::sys::close_all_but(Vec::new());
                unmount();
                // SAFETY: leaving the child without running the parent's destructors.
                unsafe { libc::_exit(0) }
            }
            Ok(child) => child,
            Err(_) => return unmount_here(path),
        };
        while !gone() {
            // SAFETY: a plain waitpid on the child just forked.
            if unsafe { libc::waitpid(child, std::ptr::null_mut(), libc::WNOHANG) } != 0 {
                break;
            }
            if std::time::Instant::now() > until {
                // It may not have come to its unmount, and must not later.
                // SAFETY: the child has not been reaped.
                unsafe { libc::kill(child, libc::SIGKILL) };
                return false;
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        if !gone() {
            return false;
        }
    }
    matches!(mounted(path), Ok(false))
}

/// Unmounts what is at `path`, one on top of another too; whether nothing is
/// left.
fn unmount_here(path: &str) -> bool {
    for _ in 0..16 {
        if matches!(mounted(path), Ok(false)) {
            return true;
        }
        if super::sys::umount_lazy(Path::new(path)).is_err() {
            break;
        }
    }
    matches!(mounted(path), Ok(false))
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    fn mounted(path: &str) -> bool {
        super::mounted(path).unwrap()
    }

    #[test]
    fn passwords_stay_out_of_errors() {
        assert_eq!(hide_password("username=u,password=secret,vers=3.0"), "username=u,password=********,vers=3.0");
    }

    /// The unmount of a dead server's export returns long after the name was
    /// free. By then it can be a new volume's.
    #[test]
    fn a_late_unmount_leaves_what_is_mounted_there_since() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root to mount");
            return;
        }
        let at = std::env::temp_dir().canonicalize().unwrap().join(format!("ctrs-late-unmount-{}", std::process::id()));
        fs::create_dir_all(&at).unwrap();
        super::super::sys::in_one_thread(std::time::Duration::from_secs(30), || {
            let path = at.to_str().unwrap();
            let mount = || super::super::sys::mount(c"tmpfs", &super::super::sys::cstr(&at).unwrap(), c"tmpfs", 0, None);
            if let Err(e) = mount() {
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
                eprintln!("skipped: this environment forbids mounts");
                return;
            }
            // The kernel's list is read whatever is mounted beside it.
            let old = at.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
            fs::create_dir(&old).unwrap();
            super::super::sys::mount(c"tmpfs", &super::super::sys::cstr(&old).unwrap(), c"tmpfs", 0, None).unwrap();
            assert!(mounted(path));
            assert_eq!(super::super::container::mount_of(&old).unwrap().0, format!("{path}/caf\u{fffd}"));
            super::super::sys::umount_lazy(&old).unwrap();
            // The child is held as its unmount would be, once the name is free.
            assert!(release_with(path, || {
                super::super::sys::umount_lazy(&at).unwrap();
                // SAFETY: stops this child.
                unsafe { libc::raise(libc::SIGSTOP) };
            }));
            mount().unwrap();
            fs::write(at.join("new"), "").unwrap();
            // SAFETY: finds the one child there is, lets it go on and reaps it.
            unsafe {
                let child = libc::waitpid(-1, std::ptr::null_mut(), libc::WUNTRACED);
                assert!(child > 0 && libc::kill(child, libc::SIGCONT) == 0);
                assert_eq!(libc::waitpid(child, std::ptr::null_mut(), 0), child);
            }
            assert!(at.join("new").exists(), "the new volume was unmounted");
            // Two on top of each other both go.
            mount().unwrap();
            assert!(release(path) && !mounted(path));

            // What is not unmounted in time stays, also from then on.
            mount().unwrap();
            assert!(!release_with(path, || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let _ = super::super::sys::umount_lazy(&at);
            }));
            // SAFETY: as above, each child there was.
            while unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } > 0 {}
            assert!(mounted(path));

            // Without a descriptor to look with, it may still be mounted: what
            // is in it would be deleted with the volume.
            fs::write(at.join("new"), "").unwrap();
            // SAFETY: plain data, read and set in this child.
            unsafe {
                let mut limit: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
                let none = libc::rlimit { rlim_cur: 0, ..limit };
                libc::setrlimit(libc::RLIMIT_NOFILE, &none);
                let released = release(path);
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
                assert!(!released && at.join("new").exists());
            }
            assert!(release(path));
        });
        fs::remove_dir(&at).unwrap();
    }

    #[test]
    fn only_inside_the_volume_store() {
        assert!(ensure("/etc", "tmpfs", "tmpfs", "0", "").is_err());
        assert!(ensure("/var/lib/ctrs/volumes/../../etc/_data", "tmpfs", "tmpfs", "0", "").is_err());
    }

    #[test]
    fn image_mounts_only_under_the_image_mount_store() {
        let layers = std::path::Path::new("/var/lib/ctrs/layers");
        let mut mounts = ImageMounts::new(IMAGES);
        assert!(mounts.mount("c1", layers, "/etc", "sha256:11").is_err());
        assert!(mounts.mount("c1", layers, "/run/ctrs/image-mounts/../../etc", "sha256:11").is_err());
        // The layer store is looked at before anything is mounted.
        let err = mounts.mount("c1", layers, "/run/ctrs/image-mounts/ab", "sha256:11").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(err.to_string(), "layer sha256:11 is not unpacked");
    }

    /// A scratch directory with a layer store of two unpacked layers, each
    /// holding a file named after it and one that both have, and their
    /// digests as an image lists them.
    fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let root = std::env::temp_dir().join(format!("ctrs-image-mounts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let layers = root.join("layers");
        let mut digests = Vec::new();
        for (layer, file) in [("a", "base"), ("b", "top")] {
            let digest = format!("sha256:{}", layer.repeat(64));
            let dir = super::super::layers::dir(&layers, &digest).unwrap();
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(file), file).unwrap();
            fs::write(dir.join("both"), file).unwrap();
            fs::write(layers.join(format!("{}.done", layer.repeat(64))), "").unwrap();
            digests.push(digest);
        }
        (root, layers, digests.join(","))
    }

    fn root() -> bool {
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if !root {
            eprintln!("skipped: needs root for overlayfs");
        }
        root
    }

    #[test]
    fn an_image_mount_goes_with_the_last_container_started_with_it() {
        if !root() {
            return;
        }
        let (root, layers, digests) = scratch("last");
        let store = format!("{}/image-mounts/", root.display());
        let (shared, own) = (format!("{store}shared"), format!("{store}own"));
        let mut mounts = ImageMounts::new(&store);
        mounts.mount("c1", &layers, &shared, &digests).unwrap();
        mounts.mount("c2", &layers, &shared, &digests).unwrap();
        mounts.mount("c2", &layers, &own, &digests).unwrap();
        mounts.mount("c3", &layers, &own, &digests).unwrap();
        assert!(mounted(&shared) && mounted(&own));
        assert_eq!(fs::read_to_string(format!("{shared}/top")).unwrap(), "top", "the image's layers, stacked");
        assert_eq!(fs::read_to_string(format!("{shared}/base")).unwrap(), "base");
        assert_eq!(fs::read_to_string(format!("{shared}/both")).unwrap(), "top", "the layers are upside down");

        mounts.removed("c1");
        assert!(mounted(&shared), "a container started with it remains");
        mounts.removed("c2");
        assert!(!mounted(&shared), "the last container started with it is gone");
        assert!(mounted(&own), "c3 still holds the other");
        mounts.retain(|id| id == "c1");
        assert!(!mounted(&own), "a container the agent no longer keeps is gone");

        mounts.mount("c4", &layers, &shared, &digests).unwrap();
        assert!(mounted(&shared), "a later start stacks it again");
        mounts.removed("c4");
        assert!(!mounted(&shared));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_agent_that_stopped_leaves_no_image_mount_behind() {
        if !root() {
            return;
        }
        let (root, layers, digests) = scratch("sweep");
        let (store, other) = (format!("{}/image-mounts/", root.display()), format!("{}/other/", root.display()));
        let mut before = ImageMounts::new(&store);
        let mut elsewhere = ImageMounts::new(&other);
        for path in ["a", "b"] {
            before.mount("c1", &layers, &format!("{store}{path}"), &digests).unwrap();
        }
        elsewhere.mount("c1", &layers, &format!("{other}a"), &digests).unwrap();

        ImageMounts::new(&store).release_all();
        assert!(!mounted(&format!("{store}a")) && !mounted(&format!("{store}b")), "every overlay in the store goes");
        assert!(mounted(&format!("{other}a")), "and nothing outside it");
        elsewhere.removed("c1");
        let _ = fs::remove_dir_all(&root);
    }
}
