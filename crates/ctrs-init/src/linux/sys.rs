//! Thin wrappers over the syscalls the guest uses. Everything unsafe lives
//! here or right next to the one call that needs it.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// How much a pipe or a terminal holds that can be read now.
pub fn readable(fd: &OwnedFd) -> usize {
    let mut n: libc::c_int = 0;
    // SAFETY: a descriptor we hold and an int the call writes.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD as _, &mut n) } < 0 { 0 } else { n as usize }
}

/// Whether reading from `fd` would say something now, its end included.
pub fn ready(fd: RawFd) -> bool {
    wait_ready(fd, std::time::Duration::ZERO)
}

/// [`ready`], once it is or `wait` is over.
pub fn wait_ready(fd: RawFd, wait: std::time::Duration) -> bool {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut ready, 1, wait.as_millis() as libc::c_int) == 1 }
}

pub fn boottime_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn check(ret: libc::c_long, what: &str) -> io::Result<libc::c_long> {
    if ret < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("{what}: {e}")));
    }
    Ok(ret)
}

pub fn cstr(p: impl AsRef<Path>) -> io::Result<CString> {
    CString::new(p.as_ref().as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

pub fn mount(src: &CStr, target: &CStr, fstype: &CStr, flags: libc::c_ulong, data: Option<&CStr>) -> io::Result<()> {
    // SAFETY: every pointer is a valid NUL-terminated string or null.
    let ret = unsafe {
        libc::mount(src.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, data.map_or(std::ptr::null(), |d| d.as_ptr().cast()))
    };
    check(ret as _, &format!("mount {}", target.to_string_lossy())).map(drop)
}

/// Mounts with no source or type, for changing propagation (`MS_PRIVATE` …).
pub fn remount(target: &CStr, flags: libc::c_ulong) -> io::Result<()> {
    // SAFETY: `target` is a valid NUL-terminated string; the rest may be null.
    let ret = unsafe { libc::mount(std::ptr::null(), target.as_ptr(), std::ptr::null(), flags, std::ptr::null()) };
    check(ret as _, &format!("remount {}", target.to_string_lossy())).map(drop)
}

pub fn umount(target: &Path) -> io::Result<()> {
    let t = cstr(target)?;
    // SAFETY: `t` is a valid NUL-terminated string.
    check(unsafe { libc::umount2(t.as_ptr(), 0) } as _, "umount").map(drop)
}

pub fn umount_lazy(target: &Path) -> io::Result<()> {
    let t = cstr(target)?;
    // SAFETY: `t` is a valid NUL-terminated string.
    check(unsafe { libc::umount2(t.as_ptr(), libc::MNT_DETACH) } as _, "umount").map(drop)
}

/// [`umount_lazy`] for each of `targets` that is mounted, without a wait for
/// what the end of its file system takes: the last unmount of an overlay
/// writes out all that is unsaved on the disk below it, of every container,
/// and a tmpfs frees all it holds. The names are free when this returns, and
/// a forked child has the last references.
pub fn umount_apart(targets: &[&Path]) {
    let mut last: Vec<OwnedFd> = Vec::new();
    for target in targets {
        let Ok(t) = cstr(target) else { continue };
        // SAFETY: `t` is a valid NUL-terminated string.
        let fd = unsafe { libc::open(t.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        // SAFETY: a fresh descriptor from open, owned once.
        let root = (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
        if umount_lazy(target).is_ok() {
            last.extend(root);
        }
    }
    if last.is_empty() {
        return;
    }
    let Ok((wait, go)) = pipe() else { return };
    // SAFETY: the child only waits for the parent and exits.
    if let Ok(0) = unsafe { fork() } {
        super::agent::first_to_go();
        close_all_but(last.iter().chain([&wait]).map(AsRawFd::as_raw_fd).collect());
        // Until the parent has let go of them.
        wait_ready(wait.as_raw_fd(), std::time::Duration::from_secs(60));
        // SAFETY: ends the child, and with it the last references.
        unsafe { libc::_exit(0) }
    }
    drop(last);
    drop(go);
}

/// Closes every descriptor of this forked child but stdio and `keep`.
pub fn close_all_but(mut keep: Vec<RawFd>) {
    keep.sort_unstable();
    let mut from = 3;
    for fd in keep {
        if fd > from {
            // SAFETY: closing descriptor ranges affects only this process.
            unsafe { libc::syscall(libc::SYS_close_range, from as libc::c_uint, (fd - 1) as libc::c_uint, 0) };
        }
        from = from.max(fd + 1);
    }
    // SAFETY: as above.
    unsafe { libc::syscall(libc::SYS_close_range, from as libc::c_uint, libc::c_uint::MAX, 0) };
}

pub fn mkdir(p: &CStr, mode: libc::mode_t) {
    // SAFETY: `p` is a valid NUL-terminated string. EEXIST is expected and fine.
    unsafe { libc::mkdir(p.as_ptr(), mode) };
}

pub fn mknod(p: &CStr, mode: libc::mode_t, major: u32, minor: u32) -> io::Result<()> {
    // SAFETY: `p` is a valid NUL-terminated string.
    let ret = unsafe { libc::mknod(p.as_ptr(), mode, libc::makedev(major, minor)) };
    check(ret as _, &format!("mknod {}", p.to_string_lossy())).map(drop)
}

pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } as _, "pipe2")?;
    // SAFETY: pipe2 succeeded, so both descriptors are fresh and ours.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// A text file, with U+FFFD for each part that is not UTF-8: old account files
/// and comments are not, and a process's name can be anything.
pub fn read_text(p: impl AsRef<Path>) -> io::Result<String> {
    std::fs::read(p).map(|b| String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

pub fn write_file(p: &str, contents: &str) -> io::Result<()> {
    std::fs::write(p, contents).map_err(|e| io::Error::new(e.kind(), format!("write {p}: {e}")))
}

/// Brings the loopback interface up in the current network namespace.
pub fn loopback_up() -> io::Result<()> {
    // SAFETY: plain socket creation; the fd is owned immediately.
    let fd = check(unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) } as _, "socket")?;
    // SAFETY: `fd` is a fresh, valid descriptor that nothing else owns.
    let sock = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    // SAFETY: ifreq is plain data; all-zero is a valid value.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(b"lo\0") {
        *dst = *src as libc::c_char;
    }
    req.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
    use std::os::fd::AsRawFd;
    // SAFETY: `req` is a valid ifreq for SIOCSIFFLAGS.
    check(unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCSIFFLAGS as libc::Ioctl, &req) } as _, "lo up").map(drop)
}

pub fn sethostname(name: &[u8]) -> io::Result<()> {
    // SAFETY: `name` is valid for `name.len()` bytes.
    check(unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) } as _, "sethostname").map(drop)
}

pub fn setdomainname(name: &[u8]) -> io::Result<()> {
    // SAFETY: `name` is valid for `name.len()` bytes.
    check(unsafe { libc::setdomainname(name.as_ptr().cast(), name.len()) } as _, "setdomainname").map(drop)
}

/// Arguments for clone3(2). libc has no definition for it on musl yet.
#[repr(C)]
#[derive(Default)]
pub struct CloneArgs {
    pub flags: u64,
    pub pidfd: u64,
    pub child_tid: u64,
    pub parent_tid: u64,
    pub exit_signal: u64,
    pub stack: u64,
    pub stack_size: u64,
    pub tls: u64,
    pub set_tid: u64,
    pub set_tid_size: u64,
    pub cgroup: u64,
}

pub const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;

/// Like fork(), but straight into new namespaces and a cgroup. Returns 0 in
/// the child and the child's pid in the parent. Refused, as [`fork`] is,
/// while this process has more than one thread.
///
/// # Safety
/// The child runs on a copy of the caller's stack and must exec or `_exit`,
/// never return into the caller's callers.
pub unsafe fn clone3(args: &CloneArgs) -> io::Result<libc::pid_t> {
    one_thread("clone3")?;
    // SAFETY: `args` is a valid clone_args of the size passed, and this
    // process has a single thread for the child to copy.
    let ret = unsafe { libc::syscall(libc::SYS_clone3, args as *const CloneArgs, std::mem::size_of::<CloneArgs>()) };
    check(ret, "clone3").map(|p| p as libc::pid_t)
}

/// fork(), refused while this process has more than one thread. The child of
/// a fork or a raw clone3 is a copy of the calling thread alone: a lock
/// another thread held stays held in it for good (Rust's stdio and
/// environment locks, and after a raw clone3, which skips libc's fork
/// handlers, musl's allocator lock), and musl's set*id in a raw-cloned child
/// signals threads that are not there and fails without setting errno.
///
/// # Safety
/// The child must exec or `_exit`, never return into the caller's callers.
pub unsafe fn fork() -> io::Result<libc::pid_t> {
    one_thread("fork")?;
    // SAFETY: this process has a single thread for the child to copy.
    check(unsafe { libc::fork() } as _, "fork").map(|p| p as libc::pid_t)
}

/// Threads in this process, as the kernel counts them (`num_threads` in
/// /proc/self/stat).
pub fn threads() -> io::Result<usize> {
    let stat = std::fs::read_to_string("/proc/self/stat")?;
    // pid (comm) state …: comm may hold spaces and parentheses.
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(17))
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "/proc/self/stat has no thread count"))
}

fn one_thread(what: &str) -> io::Result<()> {
    match threads() {
        Ok(1) => Ok(()),
        Ok(n) => Err(io::Error::other(format!("{what} refused: the agent has {n} threads, and a copy of it must start from one"))),
        Err(e) => Err(io::Error::new(e.kind(), format!("{what} refused: counting the agent's threads: {e}"))),
    }
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CapData {
    pub effective: u32,
    pub permitted: u32,
    pub inheritable: u32,
}

const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// This thread's capability sets, as capget(2) returns them: two words each.
pub fn capget() -> io::Result<[CapData; 2]> {
    let mut header = CapHeader { version: CAPABILITY_VERSION_3, pid: 0 };
    let mut data = [CapData::default(); 2];
    // SAFETY: a v3 header and the two data words it requires.
    check(unsafe { libc::syscall(libc::SYS_capget, &mut header as *mut CapHeader, data.as_mut_ptr()) }, "capget")?;
    Ok(data)
}

pub fn capset(data: &[CapData; 2]) -> io::Result<()> {
    let mut header = CapHeader { version: CAPABILITY_VERSION_3, pid: 0 };
    // SAFETY: a v3 header and the two data words it requires.
    check(unsafe { libc::syscall(libc::SYS_capset, &mut header as *mut CapHeader, data.as_ptr()) }, "capset").map(drop)
}

/// Empties the inheritable set, and with it the ambient set. A container
/// starts with none, as runc starts Docker's. On a Linux host the agent
/// inherits whatever its parent had, and a root exec makes the inheritable
/// set permitted, beyond the bounding set the container was given.
pub fn clear_inheritable_caps() -> io::Result<()> {
    let mut data = capget()?;
    for word in &mut data {
        word.inheritable = 0;
    }
    capset(&data)
}

/// After a switch to a non-root user with `PR_SET_KEEPCAPS`: the permitted
/// and effective sets become the container's capabilities (`mask`, bit N
/// for capability N) within what the process still holds, and the
/// inheritable set stays empty, as runc leaves a non-root container user.
pub fn keep_user_caps(mask: u64) -> io::Result<()> {
    let mut data = capget()?;
    for (i, word) in data.iter_mut().enumerate() {
        let allowed = (mask >> (32 * i)) as u32;
        word.permitted &= allowed;
        word.effective = word.permitted;
        word.inheritable = 0;
    }
    capset(&data)
}

/// Writes the agent's start-failure line for `what` to `fd` and exits 127.
/// Only for the child between clone and exec.
pub fn child_fail(fd: RawFd, what: &str, err: io::Error) -> ! {
    child_refuse(fd, &format!("{what}: {err}"))
}

/// A child's report of why runc would not start its program.
pub const RUNC_REFUSES: &str = "ctrs: cannot start container: ";
/// A child's report of what moby itself refuses before runc runs.
pub const DAEMON_REFUSES: &str = "ctrs: the daemon refuses the container: ";

pub fn child_refuse(fd: RawFd, why: &str) -> ! {
    child_exit(fd, &format!("{RUNC_REFUSES}{why}\n"), 127)
}

/// Writes the agent's start-failure line for something moby checks before
/// runc runs, which Docker gives without runc's words, and exits 127.
pub fn child_refuse_as_daemon(fd: RawFd, why: &str) -> ! {
    child_exit(fd, &format!("{DAEMON_REFUSES}{why}\n"), 127)
}

/// Writes `msg` straight to `fd` and exits with `status` without unwinding
/// or running any destructors. Only for the child between clone and exec.
pub fn child_exit(fd: RawFd, msg: &str, status: i32) -> ! {
    // SAFETY: writing a valid buffer to a descriptor we hold, then exiting.
    unsafe {
        libc::write(fd, msg.as_ptr().cast(), msg.len());
        libc::_exit(status)
    }
}

pub fn socketpair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` has room for the two descriptors socketpair writes.
    check(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } as _, "socketpair")?;
    // SAFETY: socketpair succeeded, so both descriptors are fresh and ours.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Sends one descriptor over a Unix socket (SCM_RIGHTS).
pub fn send_fd(sock: RawFd, fd: RawFd) -> io::Result<()> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: msghdr is plain data; all-zero is valid before filling it in.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: `msg` points at a control buffer big enough for one fd.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
        check(libc::sendmsg(sock, &msg, 0) as _, "sendmsg").map(drop)
    }
}

/// What came over a socket: a descriptor, or the bytes of an error message.
pub enum Received {
    Fd(OwnedFd),
    Message(String),
}

/// Receives one descriptor, or whatever text the peer sent instead.
pub fn recv_fd(sock: RawFd) -> io::Result<Received> {
    let mut buf = [0u8; 512];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: msghdr is plain data; all-zero is valid before filling it in.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: `msg` describes buffers we own; MSG_CMSG_CLOEXEC marks the fd.
    let n = check(unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) } as _, "recvmsg")?;
    // SAFETY: walking the control messages recvmsg filled in.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if !cmsg.is_null() && (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>());
            return Ok(Received::Fd(OwnedFd::from_raw_fd(fd)));
        }
    }
    Ok(Received::Message(String::from_utf8_lossy(&buf[..n as usize]).trim().to_owned()))
}

pub fn setns(fd: RawFd, nstype: libc::c_int) -> io::Result<()> {
    // SAFETY: plain syscall on a namespace descriptor we hold.
    check(unsafe { libc::setns(fd, nstype) } as _, "setns").map(drop)
}

/// Grows a pipe toward `want` bytes of capacity (the kernel caps at
/// `/proc/sys/fs/pipe-max-size`, usually 1 MiB). Bulk stdio streams —
/// `docker exec` output, `docker cp` — move in fewer, larger reads when
/// the pipe can hold more than the default 64 KiB. Failure is fine: the
/// pipe just stays small.
pub fn grow_pipe(fd: RawFd, want: libc::c_int) {
    // SAFETY: plain fcntl on a descriptor we own; the result is advisory.
    unsafe {
        libc::fcntl(fd, libc::F_SETPIPE_SZ, want);
    }
}

/// Gives a socket `want` bytes of send and receive buffering. Bulk
/// guest→host streams (copy-out archives, exec output) are bounded by
/// these; the kernel may cap the result. Failure is fine: the socket
/// just keeps its default.
pub fn sock_buffers(fd: RawFd, want: libc::c_int) {
    // SAFETY: setsockopt on a descriptor we own; the result is advisory.
    unsafe {
        for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
            libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&want as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t);
        }
    }
}

/// `SO_VM_SOCKETS_BUFFER_SIZE` / `_MAX_SIZE` / `_MIN_SIZE`
/// (linux/vm_sockets.h; libc doesn't name them). virtio-vsock flow
/// control runs on `buffer_size` — the receive window each side
/// advertises — which defaults to only 256 KiB. `SO_SNDBUF` does not
/// affect it. The size is clamped to [min, max], so the cap must be
/// raised first. Failure is fine: the socket keeps its default.
pub fn vsock_stream_buffer(fd: RawFd, want: u64) {
    const SO_VM_SOCKETS_BUFFER_SIZE: libc::c_int = 0;
    const SO_VM_SOCKETS_BUFFER_MAX_SIZE: libc::c_int = 2;
    // SAFETY: setsockopt on a descriptor we own; the result is advisory.
    unsafe {
        for opt in [SO_VM_SOCKETS_BUFFER_MAX_SIZE, SO_VM_SOCKETS_BUFFER_SIZE] {
            libc::setsockopt(fd, libc::AF_VSOCK, opt, (&want as *const u64).cast(), std::mem::size_of::<u64>() as libc::socklen_t);
        }
    }
}

pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl calls on a descriptor we own.
    unsafe {
        let flags = check(libc::fcntl(fd, libc::F_GETFL) as _, "fcntl")?;
        check(libc::fcntl(fd, libc::F_SETFL, flags as libc::c_int | libc::O_NONBLOCK) as _, "fcntl").map(drop)
    }
}

/// Opens a new pseudo-terminal pair from the current mount namespace's
/// /dev/ptmx. Returns (master, slave).
pub fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    // SAFETY: plain open/ioctl calls; descriptors are owned right away.
    unsafe {
        let master = check(libc::open(c"/dev/ptmx".as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) as _, "open /dev/ptmx")?;
        let master = OwnedFd::from_raw_fd(master as RawFd);
        let unlock: libc::c_int = 0;
        check(libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK as libc::Ioctl, &unlock) as _, "unlock pty")?;
        let mut n: libc::c_uint = 0;
        check(libc::ioctl(master.as_raw_fd(), libc::TIOCGPTN as libc::Ioctl, &mut n) as _, "pty number")?;
        let path = CString::new(format!("/dev/pts/{n}")).expect("no NUL");
        let slave = check(libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) as _, "open pty slave")?;
        Ok((master, OwnedFd::from_raw_fd(slave as RawFd)))
    }
}

pub fn resize_pty(fd: RawFd, rows: u16, cols: u16) {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ with a valid winsize on a descriptor we own.
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as libc::Ioctl, &ws) };
}

/// The kernel's release, as `uname -r` prints it.
pub fn kernel_release() -> String {
    // SAFETY: utsname is plain bytes; all zero is a valid value.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: uname fills the struct it is given.
    if unsafe { libc::uname(&mut u) } != 0 {
        return String::new();
    }
    // SAFETY: the kernel NUL-terminates every utsname field.
    unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }.to_string_lossy().into_owned()
}

/// Runs `body` in a forked child, which has one thread whatever runs beside
/// the test, and fails the test if `body` panics or does not finish within
/// `limit`.
#[cfg(test)]
pub fn in_one_thread(limit: std::time::Duration, body: impl FnOnce()) {
    // SAFETY: the child runs `body` in a process group of its own and exits.
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "fork: {}", io::Error::last_os_error());
    if child == 0 {
        // SAFETY: plain setpgid on this process.
        unsafe { libc::setpgid(0, 0) };
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_err();
        // SAFETY: leaving the forked child without running the test harness.
        unsafe { libc::_exit(i32::from(failed)) }
    }
    // SAFETY: the same group assignment the child makes; whichever runs first decides.
    unsafe { libc::setpgid(child, child) };
    let deadline = std::time::Instant::now() + limit;
    let mut status = 0;
    loop {
        // SAFETY: `child` is this test's own unreaped child.
        let reaped = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
        if reaped == child {
            break;
        }
        assert_eq!(reaped, 0, "waitpid: {}", io::Error::last_os_error());
        if std::time::Instant::now() >= deadline {
            // SAFETY: the group holds only the child and what it started.
            unsafe { libc::kill(-child, libc::SIGKILL) };
            // SAFETY: reaping the child killed above.
            unsafe { libc::waitpid(child, &mut status, 0) };
            panic!("the one-thread test process did not finish within {limit:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "the one-thread test process failed (status {status})");
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP_NET_ADMIN: u32 = 12;

    /// The end of a container's root file system wrote out what every other
    /// one had not saved, and nothing else was done until it had.
    #[test]
    fn an_unmount_apart_does_not_wait_for_the_end_of_the_file_system() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root to mount");
            return;
        }
        let at = std::env::temp_dir().join(format!("ctrs-umount-apart-{}", std::process::id()));
        std::fs::create_dir_all(&at).unwrap();
        in_one_thread(std::time::Duration::from_secs(60), || {
            // Freeing many files takes a while, as saving does.
            let took = |unmount: &dyn Fn()| {
                if let Err(e) = mount(c"tmpfs", &cstr(&at).unwrap(), c"tmpfs", 0, None) {
                    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
                    eprintln!("skipped: this environment forbids mounts");
                    return None;
                }
                for n in 0..100_000 {
                    std::fs::File::create(at.join(n.to_string())).unwrap();
                }
                let started = std::time::Instant::now();
                unmount();
                let took = started.elapsed();
                assert_eq!(std::fs::read_dir(&at).unwrap().count(), 0, "it is still mounted");
                Some(took)
            };
            let Some(waited) = took(&|| umount_lazy(&at).unwrap()) else { return };
            let apart = took(&|| umount_apart(&[&at, &at.join("nothing")])).unwrap();
            assert!(apart < waited / 2, "{apart:?} beside {waited:?}");
            let mut status = 0;
            // SAFETY: reaps the one child there is.
            assert!(unsafe { libc::waitpid(-1, &mut status, 0) } > 0 && status == 0);
            // Nothing mounted: no child for it.
            umount_apart(&[&at]);
            // SAFETY: as above.
            assert_eq!(unsafe { libc::waitpid(-1, &mut status, 0) }, -1);
        });
        std::fs::remove_dir(&at).unwrap();
    }

    /// clone3, whose clone exits at once.
    fn clone_and_exit(args: &CloneArgs) -> io::Result<libc::pid_t> {
        // SAFETY: the clone leaves through _exit below and returns nowhere.
        let cloned = unsafe { clone3(args) };
        if let Ok(0) = cloned {
            // SAFETY: leaving the clone without running anything of the test.
            unsafe { libc::_exit(0) }
        }
        cloned
    }

    /// A process with a second thread is never copied: clone3 refuses, says
    /// why, and leaves no child behind.
    #[test]
    fn a_process_with_another_thread_is_not_cloned() {
        in_one_thread(std::time::Duration::from_secs(10), || {
            let args = CloneArgs { exit_signal: libc::SIGCHLD as u64, ..Default::default() };
            let child = clone_and_exit(&args).expect("a process with one thread is cloned");
            let mut status = 0;
            // SAFETY: reaping the clone made above.
            assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);

            let (release, parked) = std::sync::mpsc::channel::<()>();
            let other = std::thread::spawn(move || parked.recv());
            let refused = clone_and_exit(&args).expect_err("a process with two threads was cloned");
            assert!(refused.to_string().contains("clone3 refused: the agent has 2 threads"), "{refused}");
            // SAFETY: a non-blocking probe for any child at all.
            assert_eq!(unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) }, -1, "a refused clone left a child");
            drop(release);
            other.join().unwrap().unwrap_err();
        });
    }

    fn ambient_raised(cap: u32) -> bool {
        // SAFETY: a plain prctl query.
        unsafe { libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_IS_SET, cap as libc::c_ulong, 0, 0) == 1 }
    }

    /// Runs in a forked child so the test process keeps its own sets.
    #[test]
    fn clearing_inheritable_caps_also_empties_ambient() {
        // SAFETY: the child only makes syscalls and exits.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let verdict = (|| -> io::Result<bool> {
                let mut data = capget()?;
                // A root test process can raise its permitted capabilities
                // into the inheritable and ambient sets, as an inherited
                // session can hand them to the agent.
                let raised = data[0].permitted & (1 << CAP_NET_ADMIN);
                data[0].inheritable |= raised;
                capset(&data)?;
                if raised != 0 {
                    // SAFETY: a plain prctl.
                    unsafe { libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_RAISE, CAP_NET_ADMIN as libc::c_ulong, 0, 0) };
                    if !ambient_raised(CAP_NET_ADMIN) {
                        return Ok(false);
                    }
                }
                clear_inheritable_caps()?;
                let after = capget()?;
                Ok(after.iter().all(|w| w.inheritable == 0) && !ambient_raised(CAP_NET_ADMIN) && after[0].permitted & raised == raised)
            })();
            // SAFETY: leaving the forked child without running the harness.
            unsafe { libc::_exit(if matches!(verdict, Ok(true)) { 0 } else { 1 }) }
        }
        let mut status = 0;
        // SAFETY: waiting for the child forked above.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "status {status}");
    }
}
