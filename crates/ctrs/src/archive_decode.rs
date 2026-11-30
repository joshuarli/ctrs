//! go-archive's compression detection and decoding, shared by the client
//! (`docker cp` from the engine) and the engine (`docker import`,
//! `docker cp` uploads): tar as it is, gzip in the caller's process, and
//! bzip2, xz and zstd through `PROGRAM -d -c -q` on the host's `PATH`, the
//! way go-archive's `cmdStream` runs xz. Docker decodes bzip2 and zstd in
//! its own process; ctrs has no decoder of its own for either, so it runs
//! theirs and says so when there is none.

use std::io;
use std::io::Read;
use std::sync::Mutex;

/// The bytes that name every compression, and a zstd stream that opens with
/// a skippable frame.
pub const HEAD: usize = 10;

/// How an archive is compressed, as go-archive's `DetectCompression` tells
/// it from the archive's first bytes; any other archive is tar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    Tar,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl Compression {
    /// go-archive's magic numbers over however much of the archive the
    /// caller read: `head` of six bytes names every compression but a zstd
    /// stream whose first frame is skippable, which needs its eight.
    pub fn of(head: &[u8]) -> Compression {
        let skippable = head.len() >= 8 && u32::from_le_bytes([head[0], head[1], head[2], head[3]]) & 0xffff_fff0 == 0x184d_2a50;
        if head.starts_with(&[0x42, 0x5a, 0x68]) {
            Compression::Bzip2
        } else if head.starts_with(&[0x1f, 0x8b, 0x08]) {
            Compression::Gzip
        } else if head.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
            Compression::Xz
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || skippable {
            Compression::Zstd
        } else {
            Compression::Tar
        }
    }

    /// The program on `PATH` that decodes it, where the caller's process
    /// does not.
    pub fn program(self) -> Option<&'static str> {
        match self {
            Compression::Tar | Compression::Gzip => None,
            Compression::Bzip2 => Some("bzip2"),
            Compression::Xz => Some("xz"),
            Compression::Zstd => Some("zstd"),
        }
    }
}

/// The archive's first `n` bytes, which may be fewer, for
/// [`Compression::of`].
pub fn head(src: &mut dyn Read, n: usize) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(n);
    src.take(n as u64).read_to_end(&mut head)?;
    Ok(head)
}

/// Which caller is decoding an archive: `docker cp` reading one from the
/// engine, or the engine reading an import or a `docker cp` upload. The
/// two differ only where this client and Docker differ: the words a
/// missing program is refused with, whether a body that cannot be written
/// to the decoder fails the read, and Go's unexpected EOF for a bzip2
/// stream that ends early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Client,
    Engine,
}

impl Caller {
    /// The words for a program that is not on `PATH`, whose `exec` error
    /// Docker would name for xz.
    pub fn missing(self, program: &str, exec: &str) -> String {
        match (self, program) {
            (_, "xz") => exec.to_owned(),
            (Caller::Client, _) => format!("ctrs client decompresses a {program} archive from the engine with {program} on PATH, and there is none ({exec}); it does not fall back to Docker"),
            (Caller::Engine, _) => format!("ctrs reads a {program}-compressed archive with {program} on the engine's PATH, and there is none ({exec})"),
        }
    }

    fn bzip2_cut_is_eof(self) -> bool {
        self == Caller::Engine
    }

    fn feed_errors_fail(self) -> bool {
        self == Caller::Engine
    }
}

/// Why an archive's tar could not be read: the decoder that ran over it
/// failed, in the words it said it with, or reading the tar did.
#[derive(Debug)]
pub enum Undecoded<E> {
    Decoder(String),
    Read(E),
}

/// Why an archive never reached its tar.
#[derive(Debug)]
pub enum Failed {
    /// No program on `PATH` decodes it, and this is the refusal's text.
    Missing(String),
    Io(io::Error),
}

/// The caller's own gzip decoder: Go's `compress/gzip` in the client, and
/// the flate reader of the caller's choice.
pub type Gunzip = for<'a> fn(Box<dyn Read + 'a>) -> io::Result<Box<dyn Read + 'a>>;

/// go-archive's `DecompressStream`, run to its end: the archive's `head`
/// and the rest of its body, decoded as `Compression::of` names, with
/// `read` reading the tar. A decoder that runs on `PATH` runs on another
/// thread, and fails the read with its exit status and what it wrote to
/// standard error, or with Go's unexpected EOF for a cut bzip2 stream the
/// engine decodes.
pub fn decode<'a, T: Send, E: Send>(
    head: Vec<u8>,
    body: Box<dyn Read + 'a>,
    caller: Caller,
    gunzip: Gunzip,
    read: impl FnOnce(&mut dyn Read) -> Result<T, E> + Send,
) -> Result<Result<T, Undecoded<E>>, Failed> {
    let compression = Compression::of(&head);
    let stream: Box<dyn Read + 'a> = Box::new(io::Cursor::new(head).chain(body));
    let Some(program) = compression.program() else {
        let mut tar = if compression == Compression::Gzip { gunzip(stream).map_err(Failed::Io)? } else { stream };
        return Ok(read(&mut *tar).map_err(Undecoded::Read));
    };
    let mut stream = stream;
    let spawned = std::process::Command::new(program).args(["-d", "-c", "-q"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn();
    let mut child = match spawned {
        Ok(child) => Reaped(child),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let exec = format!("exec: \"{program}\": executable file not found in $PATH");
            return Err(Failed::Missing(caller.missing(program, &exec)));
        }
        Err(e) => return Err(Failed::Io(e)),
    };
    let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (child.0.stdin.take(), child.0.stdout.take(), child.0.stderr.take()) else {
        return Err(Failed::Io(io::Error::other(format!("{program}: no pipes"))));
    };
    let failed: Mutex<Option<String>> = Mutex::new(None);
    let (fed, result) = std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let result = read(&mut Decoded { program, caller, stdout, child: &mut child.0, stderr: &mut stderr, failed: &failed });
            let _ = child.0.kill();
            result
        });
        let fed = io::copy(&mut stream, &mut stdin);
        drop(stdin);
        (fed, reader.join())
    });
    let result = result.map_err(|_| Failed::Io(io::Error::other(format!("the {program} reader panicked"))))?;
    match fed {
        Err(e) if caller.feed_errors_fail() && e.kind() != io::ErrorKind::BrokenPipe => return Err(Failed::Io(e)),
        _ => {}
    }
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(why) => Ok(Err(Undecoded::Decoder(why))),
        None => Ok(result.map_err(Undecoded::Read)),
    }
}

/// A decoder process, killed and waited for however its import ends.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A decoder's output: at its end, the decoder's exit, and what it wrote
/// to standard error if it failed, as go-archive's `cmdStream` ends it.
struct Decoded<'a> {
    program: &'a str,
    caller: Caller,
    stdout: std::process::ChildStdout,
    child: &'a mut std::process::Child,
    stderr: &'a mut std::process::ChildStderr,
    failed: &'a Mutex<Option<String>>,
}

impl io::Read for Decoded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        let mut said = String::new();
        let _ = self.stderr.read_to_string(&mut said);
        let status = self.child.wait()?;
        if status.success() {
            return Ok(0);
        }
        let why = match status.code() {
            // bzip2 -q exits 2 without a word only when its stream ends
            // early; Go's compress/bzip2, which Docker decodes with, says
            // io.ErrUnexpectedEOF.
            Some(2) if self.program == "bzip2" && said.is_empty() && self.caller.bzip2_cut_is_eof() => "unexpected EOF".to_owned(),
            // BusyBox's bzip2 (Alpine's, and so a Linux host's) says the same
            // of a cut stream, as `bzip2: bunzip error -3`, and exits 1.
            Some(_) if self.program == "bzip2" && said.starts_with("bzip2: bunzip error") && self.caller.bzip2_cut_is_eof() => "unexpected EOF".to_owned(),
            Some(c) => format!("exit status {c}: {said}"),
            None => format!("signal: killed: {said}"),
        };
        *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
        Err(io::Error::other(why))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compression_is_detected_as_go_archive_does() {
        assert_eq!(Compression::of(&[0x1f, 0x8b, 8, 0, 0, 0]), Compression::Gzip);
        assert_eq!(Compression::of(&[0x1f, 0x8b, 7, 0, 0, 0]), Compression::Tar, "gzip's magic includes deflate");
        assert_eq!(Compression::of(b"BZh91A"), Compression::Bzip2);
        assert_eq!(Compression::of(&[0xfd, b'7', b'z', b'X', b'Z', 0]), Compression::Xz);
        assert_eq!(Compression::of(&[0x28, 0xb5, 0x2f, 0xfd, 0, 0]), Compression::Zstd);
        assert_eq!(Compression::of(&[0x50, 0x2a, 0x4d, 0x18, 0x01, 0x00, 0x00, 0x00]), Compression::Zstd, "a skippable frame opens a zstd stream");
        assert_eq!(Compression::of(b"etc/ho"), Compression::Tar);
        assert_eq!(Compression::of(b""), Compression::Tar);
        assert_eq!(Compression::of(&[0x50, 0x2a, 0x4d, 0x18, 0x01, 0x00]), Compression::Tar, "six bytes cannot tell a skippable frame");
    }

    #[test]
    fn a_head_is_read_short() {
        let mut src = &b"abc"[..];
        assert_eq!(head(&mut src, HEAD).unwrap(), b"abc");
        let mut src = &b"abcdefghijkl"[..];
        assert_eq!(head(&mut src, HEAD).unwrap(), b"abcdefghij");
        assert_eq!(src, b"kl");
    }
}
