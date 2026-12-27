//! Stacks an image's layers with overlayfs.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use super::sys;

/// overlayfs's own limit (`OVL_MAX_STACK`): an image's layers and the
/// container's init layer.
const MAX_STACK: usize = ctrs_proto::MAX_LAYERS + 1;

/// mount(2) copies one page of options and cuts off the rest without a word,
/// so the last layers' names were lost: 4096 bytes on most machines, room
/// for the names of 58 layers and a container's directories.
const OPTIONS: usize = 4096;

/// Mounts the directories `lower`, top first with `:` between, at `target`:
/// read-only, or below the upper and work directories `writable`. Many of
/// them go in as short links in a directory beside `target`, which is the
/// working directory meanwhile: only for a process with one thread then. The
/// new mount calls that take a layer at a time are missing from older kernels.
pub fn mount(lower: &str, writable: Option<(&Path, &Path)>, target: &Path) -> io::Result<()> {
    mount_with(lower, writable, "", target)
}

/// [`mount`] for a layer that is made and unmounted at once. The last unmount
/// of a writable overlay writes out all that is unsaved on its disk, of every
/// container, but not of a `volatile` one (Linux 5.10).
pub fn mount_unsaved(lower: &str, writable: (&Path, &Path), target: &Path) -> io::Result<()> {
    mount_with(lower, Some(writable), ",volatile", target).or_else(|_| mount(lower, Some(writable), target))
}

fn mount_with(lower: &str, writable: Option<(&Path, &Path)>, more: &str, target: &Path) -> io::Result<()> {
    let count = lower.split(':').count();
    if count > MAX_STACK {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{count} layers are too many: overlayfs stacks at most {MAX_STACK}")));
    }
    let (rest, flags) = match writable {
        // With an index a layer can't be mounted while an unmount of it still
        // saves its files: off, as Docker has it, where that is not the default.
        // The kernel calls writes through two mounts of a layer undefined, but
        // nothing can write through the old one: its processes are gone, and
        // the last references to it (`sys::umount_apart`) only end it.
        Some((upper, work)) => {
            let index = if fs::read_to_string("/sys/module/overlay/parameters/index").is_ok_and(|on| on.starts_with('Y')) { ",index=off" } else { "" };
            (format!(",upperdir={},workdir={}{index}{more}", upper.display(), work.display()), 0)
        }
        None => (String::new(), libc::MS_RDONLY),
    };
    let at = sys::cstr(target)?;
    let stack = |lower: &str| {
        let options = CString::new(format!("lowerdir={lower}{rest}"))?;
        // SAFETY: valid NUL-terminated strings; overlayfs takes its options as data.
        let mounted = unsafe { libc::mount(c"overlay".as_ptr(), at.as_ptr(), c"overlay".as_ptr(), flags, options.as_ptr().cast()) };
        if mounted == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    };
    if "lowerdir=".len() + lower.len() + rest.len() < OPTIONS {
        return stack(lower);
    }
    let links = target.with_file_name(format!("links.{}", std::process::id()));
    let _ = fs::remove_dir_all(&links);
    fs::create_dir(&links)?;
    let stacked = link_all(lower, &links).and_then(|names| within(&links, || stack(&names)));
    let _ = fs::remove_dir_all(&links);
    stacked
}

/// Links to each of `lower` in `links`, and their names as `lower` has them.
fn link_all(lower: &str, links: &Path) -> io::Result<String> {
    let mut names = Vec::new();
    for (n, dir) in lower.split(':').enumerate() {
        let name = n.to_string();
        std::os::unix::fs::symlink(std::path::absolute(dir)?, links.join(&name))?;
        names.push(name);
    }
    Ok(names.join(":"))
}

/// Runs `f` with `dir` as the working directory. Every other path of the
/// agent's goes by the one it has, so it can't go on without that.
fn within<T>(dir: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let own = fs::File::open(".")?;
    std::env::set_current_dir(dir)?;
    let done = f();
    // SAFETY: a directory we hold open.
    if unsafe { libc::fchdir(own.as_raw_fd()) } != 0 {
        eprintln!("ctrs-init: cannot return to its own directory: {}", io::Error::last_os_error());
        std::process::abort();
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// Every number of layers around the limits: of one page of options, of
    /// Docker (127), and overlayfs's own.
    #[test]
    fn any_number_of_layers_that_overlayfs_takes_is_stacked_in_order() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for overlayfs");
            return;
        }
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!("ctrs-overlay-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let probe = root.join("probe");
        fs::create_dir(&probe).unwrap();
        if let Err(e) = sys::mount(c"tmpfs", &sys::cstr(&probe).unwrap(), c"tmpfs", 0, None) {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
            eprintln!("skipped: this environment forbids mounts");
            let _ = fs::remove_dir_all(&root);
            return;
        }
        sys::umount(&probe).unwrap();
        // Relative, as the agent names its layers.
        let store = root.join("layers");
        let name = |n: usize| format!("{n:064}");
        let odd = "a,b:c\\d";
        for n in 0..=MAX_STACK {
            let layer = store.join(name(n));
            for dir in ["each", "gone", "opaque", odd] {
                fs::create_dir_all(layer.join(dir)).unwrap();
            }
            fs::write(layer.join("last"), n.to_string()).unwrap();
            fs::write(layer.join(format!("each/{n}")), "").unwrap();
            fs::write(layer.join(odd).join(format!("{odd}{n}")), "").unwrap();
            // Each hides what the one below has in these two.
            if n > 0 {
                let whiteout = sys::cstr(layer.join(format!("gone/{}", n - 1))).unwrap();
                // SAFETY: a valid NUL-terminated path.
                assert_eq!(unsafe { libc::mknod(whiteout.as_ptr(), libc::S_IFCHR, 0) }, 0, "{}", io::Error::last_os_error());
            }
            fs::write(layer.join(format!("gone/{n}")), "").unwrap();
            fs::write(layer.join(format!("opaque/{n}")), "").unwrap();
            // SAFETY: valid NUL-terminated strings and a value of the length given.
            let set = unsafe { libc::setxattr(sys::cstr(layer.join("opaque")).unwrap().as_ptr(), c"trusted.overlay.opaque".as_ptr(), c"y".as_ptr().cast(), 1, 0) };
            assert_eq!(set, 0, "{}", io::Error::last_os_error());
        }
        sys::in_one_thread(std::time::Duration::from_secs(60), || {
            std::env::set_current_dir(&store).unwrap();
            for count in [1, 57, 58, 59, 60, 127, 200, MAX_STACK] {
                let base = root.join(format!("{}{count}", "c".repeat(60)));
                let [upper, work, at] = ["upper", "work", "rootfs"].map(|d| base.join(d));
                for d in [&upper, &work, &at] {
                    fs::create_dir_all(d).unwrap();
                }
                let lower = (0..count).rev().map(name).collect::<Vec<_>>().join(":");
                for writable in [Some((upper.as_path(), work.as_path())), None] {
                    if count == 1 && writable.is_none() {
                        continue; // one layer alone is no stack
                    }
                    mount(&lower, writable, &at).unwrap_or_else(|e| panic!("{count} layers: {e}"));
                    let names = |dir: &str| {
                        let mut n: Vec<String> = fs::read_dir(at.join(dir)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
                        n.sort();
                        n
                    };
                    let top = (count - 1).to_string();
                    assert_eq!(fs::read_to_string(at.join("last")).unwrap(), top);
                    assert_eq!((names("gone"), names("opaque")), (vec![top.clone()], vec![top]));
                    assert_eq!((names("each").len(), names(odd).len()), (count, count));
                    assert_eq!(fs::write(at.join("new"), "").is_ok(), writable.is_some());
                    sys::umount(&at).unwrap();
                }
                assert_eq!(upper.join("new").metadata().unwrap().size(), 0);
                assert_eq!(fs::read_dir(&base).unwrap().count(), 3, "links are left");
                assert_eq!(std::env::current_dir().unwrap(), store);
            }
            // The layer that is made at a start is not saved by its unmount.
            let base = root.join("unsaved");
            let [upper, work, at] = ["upper", "work", "rootfs"].map(|d| base.join(d));
            for d in [&upper, &work, &at] {
                fs::create_dir_all(d).unwrap();
            }
            mount_unsaved(&name(0), (&upper, &work), &at).unwrap();
            let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
            let mounted = mounts.lines().find(|l| l.contains(at.to_str().unwrap())).unwrap();
            assert!(mounted.contains("volatile"), "{mounted}");
            fs::write(at.join("new"), "it").unwrap();
            sys::umount(&at).unwrap();
            assert_eq!(fs::read_to_string(upper.join("new")).unwrap(), "it");

            let base = root.join("over");
            fs::create_dir(&base).unwrap();
            let lower = (0..=MAX_STACK).map(name).collect::<Vec<_>>().join(":");
            assert_eq!(mount(&lower, None, &base.join("rootfs")).unwrap_err().to_string(), "501 layers are too many: overlayfs stacks at most 500");
            assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
        });
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
