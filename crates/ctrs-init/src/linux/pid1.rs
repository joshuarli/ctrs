//! `--init`: the container's PID 1 is `/sbin/docker-init -- PROGRAM…`, as
//! with Docker, and that binary is this agent's own, run under that name.
//! It runs the program as its child, as tini does: signals sent to the
//! container go to the program, orphans re-parented to PID 1 are reaped, and
//! PID 1 exits with the program's status. A program that ignores SIGTERM as
//! PID 1 (the kernel drops signals PID 1 has no handler for) now stops on it.

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;

/// The path `--init` containers see it at, and the name it answers to.
pub const PATH: &std::ffi::CStr = c"/sbin/docker-init";

/// Signals left to their default action in PID 1: the ones raised by its
/// own faults, and terminal job control.
const NOT_FORWARDED: [libc::c_int; 9] =
    [libc::SIGFPE, libc::SIGILL, libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT, libc::SIGTRAP, libc::SIGSYS, libc::SIGTTIN, libc::SIGTTOU];

/// Whether this process was started as docker-init.
pub fn invoked() -> bool {
    std::env::args_os().next().is_some_and(|a| std::path::Path::new(&a).file_name().is_some_and(|n| n == "docker-init"))
}

/// docker-init's main: the program is what follows `--`.
pub fn main() -> ! {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let program = match args.iter().position(|a| a == "--") {
        Some(i) => &args[i + 1..],
        None => &args[..],
    };
    let Ok(argv) = program.iter().map(|a| CString::new(a.as_bytes())).collect::<Result<Vec<_>, _>>() else {
        eprintln!("docker-init: an argument contains NUL");
        std::process::exit(1);
    };
    if argv.is_empty() {
        eprintln!("usage: docker-init -- PROGRAM [ARG...]");
        std::process::exit(1);
    }
    supervise(&argv)
}

/// Runs `argv` as PID 1's child and supervises it. The child gets a process
/// group of its own and, on a terminal, the terminal's foreground, so ^C
/// reaches it once, not through PID 1 as well.
fn supervise(argv: &[CString]) -> ! {
    let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: signal-mask and process calls on local sets in this
    // single-threaded process; the child branch only execs or exits.
    unsafe {
        // Blocked signals queue even for PID 1, which the kernel would
        // otherwise drop without a handler; sigtimedwait takes them below.
        let mut forward: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut forward);
        for s in NOT_FORWARDED {
            libc::sigdelset(&mut forward, s);
        }
        libc::sigprocmask(libc::SIG_SETMASK, &forward, std::ptr::null_mut());
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);

        let child = libc::fork();
        if child < 0 {
            eprintln!("docker-init: fork failed: {}", std::io::Error::last_os_error());
            libc::_exit(1);
        }
        if child == 0 {
            libc::setpgid(0, 0);
            if libc::isatty(0) == 1 {
                libc::tcsetpgrp(0, libc::getpgrp());
            }
            // The program starts as Docker would start it: nothing blocked,
            // default actions.
            libc::signal(libc::SIGTTIN, libc::SIG_DFL);
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            libc::execvp(ptrs[0], ptrs.as_ptr());
            let errno = std::io::Error::last_os_error().raw_os_error();
            let why = std::ffi::CStr::from_ptr(libc::strerror(errno.unwrap_or(0))).to_string_lossy();
            eprintln!("docker-init: exec {} failed: {why}", argv[0].to_string_lossy());
            libc::_exit(exec_failure_status(errno));
        }

        let wake = libc::timespec { tv_sec: 1, tv_nsec: 0 };
        loop {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let sig = libc::sigtimedwait(&forward, &mut info, &wake);
            if sig > 0 && sig != libc::SIGCHLD {
                libc::kill(child, sig);
            }
            if let Some(code) = reap(child) {
                libc::_exit(code);
            }
        }
    }
}

/// tini's status for a program it could not exec: 127 when it is not
/// there, 126 when it may not run, else 1.
fn exec_failure_status(errno: Option<i32>) -> i32 {
    match errno {
        Some(libc::ENOENT) => 127,
        Some(libc::EACCES) => 126,
        _ => 1,
    }
}

/// Reaps every exited child; the program's exit status once it has gone.
fn reap(child: libc::pid_t) -> Option<i32> {
    let mut code = None;
    loop {
        let mut status = 0;
        // SAFETY: plain waitpid on any child, without blocking.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return code;
        }
        if pid == child {
            code = Some(exit_code(status));
        }
    }
}

/// A wait status as a shell reports it: the exit code, or 128 + the signal.
fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_read_as_a_shell_reports_them() {
        assert_eq!(exit_code(3 << 8), 3);
        assert_eq!(exit_code(libc::SIGTERM), 128 + 15);
        assert_eq!(exec_failure_status(Some(libc::ENOENT)), 127);
        assert_eq!(exec_failure_status(Some(libc::EACCES)), 126);
        assert_eq!(exec_failure_status(Some(libc::ENOEXEC)), 1);
    }
}
