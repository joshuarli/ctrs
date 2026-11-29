//! The connection helper Docker CLI 29.10.0 uses for `ssh://` hosts
//! (`cli/connhelper`, `connhelper/ssh`, `connhelper/commandconn`): the URL's
//! rules, the `ssh` command line, and the process whose standard input and
//! output are the engine connection.
//!
//! One deliberate difference: the process's standard input and output are
//! one end of a socket pair, where Go gives it two pipes, so the connection
//! is a [`UnixStream`] that can be half-closed and shut down from any thread.

use std::io;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use super::gourl::Url;

/// The dummy URL Docker's HTTP client sends requests to over the helper.
pub const HELPER_HOST: &str = "docker.example.com";

/// `commandconn`'s wait for the command after its output ends.
const EOF_WAIT: Duration = Duration::from_secs(10);

/// `commandconn.kill`'s wait between SIGTERM and SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(3);

/// `stderrWriter` starts over once it holds more than this.
const STDERR_LIMIT: usize = 4096;

/// An `ssh://` host as the helper reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    user: String,
    host: String,
    port: String,
    path: String,
}

/// `connhelper.GetConnectionHelper`'s reading of `url`. Errors are Docker's
/// text: `url.Parse`'s own, or the spec's after `ssh host connection is not
/// valid: invalid SSH URL: `.
pub fn parse(url: &str) -> Result<Spec, String> {
    let parsed = Url::parse(url)?;
    let invalid = |detail: &str| format!("ssh host connection is not valid: invalid SSH URL: {detail}");
    if parsed.password {
        return Err(invalid("plain-text password is not supported"));
    }
    let (host, port) = (parsed.hostname(), parsed.port());
    if host.is_empty() {
        return Err(invalid("hostname is empty"));
    }
    if !parsed.query.is_empty() {
        return Err(invalid(&format!("query parameters are not allowed: {}", super::template::go_quote(&parsed.query))));
    }
    if !parsed.fragment.is_empty() {
        return Err(invalid(&format!("fragments are not allowed: {}", super::template::go_quote(&parsed.fragment))));
    }
    Ok(Spec { user: parsed.user.clone(), host: host.to_owned(), port: port.to_owned(), path: parsed.path.clone() })
}

impl Spec {
    /// The arguments `ssh` gets: `Spec.Command` with Docker's flags and its
    /// remote `docker … system dial-stdio`, every value from the URL quoted
    /// for a POSIX shell, as Docker quotes them.
    pub fn args(&self) -> Result<Vec<String>, String> {
        let mut args = Vec::new();
        if !self.user.is_empty() {
            args.extend(["-l".to_owned(), quote(&self.user).map_err(|e| format!("invalid user: {e}"))?]);
        }
        if !self.port.is_empty() {
            args.extend(["-p".to_owned(), quote(&self.port).map_err(|e| format!("invalid port: {e}"))?]);
        }
        args.extend(["-o ConnectTimeout=30".to_owned(), "-T".to_owned(), "--".to_owned()]);
        args.push(quote(&self.host).map_err(|e| format!("invalid host: {e}"))?);
        let mut remote = vec!["docker".to_owned()];
        if !self.path.trim_matches('/').is_empty() {
            remote.push(format!("--host=unix://{}", self.path));
        }
        remote.extend(["system".to_owned(), "dial-stdio".to_owned()]);
        let quoted: Result<Vec<String>, String> = remote.iter().map(|word| quote(word).map_err(|e| format!("invalid argument: {e}"))).collect();
        args.push(quoted?.join(" "));
        Ok(args)
    }
}

/// mvdan's `syntax.Quote` for POSIX shells, as Docker vendors it.
fn quote(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Ok("''".to_owned());
    }
    let mut shell_chars = false;
    for (offset, c) in text.char_indices() {
        if c == '\0' {
            return Err(format!("cannot quote character at byte {offset}: shell strings cannot contain null bytes"));
        }
        if !go_is_print(c) {
            return Err(format!("cannot quote character at byte {offset}: POSIX shell lacks escape sequences"));
        }
        if ";\"'()$|&><`  \t\r\n\\#{~*?[=".contains(c) {
            shell_chars = true;
        }
    }
    let keyword = matches!(text, "!" | "[[" | "]]" | "case" | "coproc" | "do" | "done" | "else" | "esac" | "fi" | "for" | "function" | "if" | "in" | "select" | "then" | "time" | "until" | "while" | "{" | "}");
    if !shell_chars && !keyword {
        return Ok(text.to_owned());
    }
    if !text.contains('\'') {
        return Ok(format!("'{text}'"));
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '`' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Ok(out)
}

/// Go's `unicode.IsPrint`, closely enough for host names and paths: the
/// ASCII space and graphic characters, and any other character that is
/// neither a control character nor a space.
fn go_is_print(c: char) -> bool {
    if c.is_ascii() {
        return c == ' ' || c.is_ascii_graphic();
    }
    !c.is_control() && !c.is_whitespace()
}

/// The command a connection runs: `ssh` and its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    program: String,
    args: Vec<String>,
}

impl Command {
    pub fn ssh(spec: &Spec) -> Result<Command, String> {
        Ok(Command { program: "ssh".to_owned(), args: spec.args()? })
    }

    /// `exec.Cmd.Args` as `%v` prints it: `[ssh -l user … dial-stdio]`.
    fn shown(&self) -> String {
        format!("[{} {}]", self.program, self.args.join(" "))
    }

    /// `commandconn.New`: starts the command with the client's environment,
    /// in a session of its own and, on Linux, killed when the client dies;
    /// the returned stream is its standard input and output.
    ///
    /// # Errors
    ///
    /// Go's `exec` words for a command that cannot be found or started.
    pub fn start(&self, env: &super::Environment) -> Result<(UnixStream, Arc<Process>), String> {
        super::log::debug(&format!("commandconn: starting {} with [{}]", self.program, self.args.join(" ")), &[]);
        let path = look_path(&self.program, env)?;
        let (ours, theirs) = UnixStream::pair().map_err(|e| super::errno_text(&e))?;
        let theirs = OwnedFd::from(theirs);
        let stdin = theirs.try_clone().map_err(|e| super::errno_text(&e))?;
        let mut command = std::process::Command::new(&path);
        command.arg0(&self.program).args(&self.args).stdin(Stdio::from(stdin)).stdout(Stdio::from(theirs)).stderr(Stdio::piped());
        // SAFETY: `own_session` runs in the child between fork and exec, where
        // only async-signal-safe calls are allowed; it makes only setsid and
        // prctl calls and allocates nothing.
        unsafe { command.pre_exec(own_session) };
        let mut child = command.spawn().map_err(|e| format!("fork/exec {}: {}", path.display(), super::errno_text(&e)))?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let (wake, woken) = UnixStream::pair().map_err(|e| super::errno_text(&e))?;
        let reader = child.stderr.take().map(|pipe| {
            let stderr = stderr.clone();
            let prefix = format!("commandconn ({}):", self.program);
            std::thread::spawn(move || collect_stderr(pipe, &woken, &stderr, &prefix))
        });
        Ok((ours, Arc::new(Process { command: self.clone(), child: Mutex::new(Some(child)), status: Mutex::new(None), stderr, reader: Mutex::new(reader), wake: Some(wake) })))
    }
}

/// `commandconn`'s `createSession` and, on Linux, `setPdeathsig`: the
/// command leads a session of its own, so no terminal signal reaches it, and
/// dies with the client.
fn own_session() -> io::Result<()> {
    // SAFETY: setsid takes no arguments and changes only the calling
    // process, the child about to exec.
    if unsafe { libc::setsid() } < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: PR_SET_PDEATHSIG takes a signal number and changes only the
        // calling process.
        if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// `exec.LookPath`: the first executable regular file of that name on
/// `PATH`, refused when it is found relative to the working directory.
fn look_path(program: &str, env: &super::Environment) -> Result<PathBuf, String> {
    let path = env.get_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(path) {
        let dir = if dir.as_os_str().is_empty() { PathBuf::from(".") } else { dir };
        let candidate = dir.join(program);
        let executable = std::fs::metadata(&candidate).is_ok_and(|m| !m.is_dir() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
        if !executable {
            continue;
        }
        if !Path::new(&candidate).is_absolute() {
            return Err(format!("exec: {}: cannot run executable found relative to current directory", super::template::go_quote(program)));
        }
        return Ok(candidate);
    }
    Err(format!("exec: {}: executable file not found in $PATH", super::template::go_quote(program)))
}

/// Copies the command's stderr into `stderr` as `stderrWriter` keeps it,
/// logging each piece at debug level, until the pipe ends or `woken` is
/// closed.
fn collect_stderr(mut pipe: std::process::ChildStderr, woken: &UnixStream, stderr: &Mutex<Vec<u8>>, prefix: &str) {
    let mut buf = vec![0u8; 4096];
    loop {
        let mut fds = [libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: woken.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        // SAFETY: poll on two pollfd entries owned by this frame.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[0].revents == 0 && fds[1].revents != 0 {
            return;
        }
        let n = match pipe.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        super::log::debug(&format!("{prefix}{}", String::from_utf8_lossy(&buf[..n])), &[]);
        let mut held = lock(stderr);
        if held.len() > STDERR_LIMIT {
            held.clear();
        }
        held.extend_from_slice(&buf[..n]);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A started command: its process, whose status is kept once it has
/// exited, and the stderr it wrote. Dropping the last handle ends it as
/// `commandconn.kill` does and joins the thread that read its stderr.
#[derive(Debug)]
pub struct Process {
    command: Command,
    child: Mutex<Option<Child>>,
    status: Mutex<Option<ExitStatus>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    wake: Option<UnixStream>,
}

impl Process {
    /// `commandConn.handleEOF`: the error a read that reached the end of the
    /// command's output returns. `None` when the command exited with status
    /// 0, so the end is an ordinary end of stream.
    pub fn eof_error(&self) -> Option<String> {
        let status = match self.wait_until(Instant::now() + EOF_WAIT) {
            Some(status) => status,
            None => return Some(format!("command {} did not exit after EOF: stderr={}", self.command.shown(), super::template::go_quote(&self.stderr_text()))),
        };
        if status.success() {
            return None;
        }
        Some(format!("command {} has exited with {}, make sure the URL is valid, and Docker 18.09 or later is installed on the remote host: stderr={}", self.command.shown(), exit_text(status), self.stderr_text()))
    }

    /// The status once the command has exited, waiting until `deadline`;
    /// the stderr reader has then read all the command wrote.
    fn wait_until(&self, deadline: Instant) -> Option<ExitStatus> {
        let mut status = lock(&self.status);
        if let Some(status) = *status {
            return Some(status);
        }
        let mut child = lock(&self.child);
        let exited = loop {
            let running = child.as_mut()?;
            match running.try_wait() {
                Ok(Some(exited)) => break exited,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Ok(None) | Err(_) => return None,
            }
        };
        *child = None;
        *status = Some(exited);
        drop(child);
        let reader = lock(&self.reader).take();
        if let Some(reader) = reader {
            while !reader.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            } else {
                *lock(&self.reader) = Some(reader);
            }
        }
        Some(exited)
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&lock(&self.stderr)).into_owned()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = lock(&self.child).take() {
            if let Ok(pid) = libc::pid_t::try_from(child.id()) {
                // SAFETY: the child has not been reaped, so its pid is still
                // ours to signal.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            let deadline = Instant::now() + KILL_WAIT;
            loop {
                match child.try_wait() {
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(Some(_)) | Err(_) => break,
                }
            }
        }
        drop(self.wake.take());
        if let Some(reader) = lock(&self.reader).take() {
            let _ = reader.join();
        }
    }
}

/// `exec.ExitError`'s text: `exit status N`, or the signal Go names.
fn exit_text(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit status {code}");
    }
    let Some(signal) = status.signal() else { return "exit status -1".to_owned() };
    let name = match signal {
        libc::SIGHUP => "hangup".to_owned(),
        libc::SIGINT => "interrupt".to_owned(),
        libc::SIGQUIT => "quit".to_owned(),
        libc::SIGILL => "illegal instruction".to_owned(),
        libc::SIGTRAP => "trace/breakpoint trap".to_owned(),
        libc::SIGABRT => if cfg!(target_os = "linux") { "aborted" } else { "abort trap" }.to_owned(),
        libc::SIGBUS => "bus error".to_owned(),
        libc::SIGFPE => "floating point exception".to_owned(),
        libc::SIGKILL => "killed".to_owned(),
        libc::SIGSEGV => "segmentation fault".to_owned(),
        libc::SIGPIPE => "broken pipe".to_owned(),
        libc::SIGALRM => "alarm clock".to_owned(),
        libc::SIGTERM => "terminated".to_owned(),
        other => format!("signal {other}"),
    };
    let core = if status.core_dumped() { " (core dumped)" } else { "" };
    format!("signal: {name}{core}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(url: &str) -> Result<Vec<String>, String> {
        parse(url)?.args()
    }

    #[test]
    fn ssh_arguments_follow_docker() {
        assert_eq!(args("ssh://docker@127.0.0.1:2222").unwrap(), ["-l", "docker", "-p", "2222", "-o ConnectTimeout=30", "-T", "--", "127.0.0.1", "docker system dial-stdio"]);
        assert_eq!(args("ssh://127.0.0.1/var/run/x.sock").unwrap(), ["-o ConnectTimeout=30", "-T", "--", "127.0.0.1", "docker '--host=unix:///var/run/x.sock' system dial-stdio"]);
        assert_eq!(args("ssh://h:22/a b").unwrap().last().unwrap(), "docker '--host=unix:///a b' system dial-stdio");
        assert_eq!(args("ssh://[::1]:22/p$x").unwrap()[5], "::1");
        assert_eq!(args("ssh://u%20x@h/").unwrap()[..2], ["-l", "'u x'"], "the user is shell-quoted although it is an argument, as in Docker");
        assert_eq!(args("ssh://h/'q").unwrap().last().unwrap(), "docker \"--host=unix:///'q\" system dial-stdio");
        assert_eq!(args("ssh://h//").unwrap().last().unwrap(), "docker system dial-stdio");
    }

    #[test]
    fn ssh_urls_fail_with_dockers_words() {
        let invalid = |detail: &str| format!("ssh host connection is not valid: invalid SSH URL: {detail}");
        assert_eq!(parse("ssh://u:pw@h").unwrap_err(), invalid("plain-text password is not supported"));
        assert_eq!(parse("ssh://h?x=1").unwrap_err(), invalid("query parameters are not allowed: \"x=1\""));
        assert_eq!(parse("ssh://h#frag").unwrap_err(), invalid("fragments are not allowed: \"frag\""));
        assert_eq!(parse("ssh://").unwrap_err(), invalid("hostname is empty"));
        assert_eq!(parse("ssh://u@:22").unwrap_err(), invalid("hostname is empty"));
        assert_eq!(parse("ssh://h:abc").unwrap_err(), "parse \"ssh://h:abc\": invalid port \":abc\" after host");
        assert!(parse("ssh://h?").is_ok(), "a lone ? is an empty query");
    }

    #[test]
    fn quoting_matches_mvdan_syntax() {
        assert_eq!(quote("").unwrap(), "''");
        assert_eq!(quote("plain-word.1:2").unwrap(), "plain-word.1:2");
        assert_eq!(quote("a=b").unwrap(), "'a=b'");
        assert_eq!(quote("done").unwrap(), "'done'");
        assert_eq!(quote("it's $x").unwrap(), "\"it's \\$x\"");
        assert!(quote("a\0b").unwrap_err().ends_with("shell strings cannot contain null bytes"));
    }

    #[test]
    fn exit_status_reads_as_gos() {
        assert_eq!(exit_text(ExitStatus::from_raw(127 << 8)), "exit status 127");
        assert_eq!(exit_text(ExitStatus::from_raw(libc::SIGKILL)), "signal: killed");
    }
}
