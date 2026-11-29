//! Tar archives for `cp`, as moby's `go-archive` reads and writes them:
//! a streaming reader of USTAR, PAX and GNU headers, a streaming writer of
//! a local path in PAX-capable USTAR (`TarWithOptions`), and extraction
//! into a directory (`Untar` with `NoLchown` and `NoOverwriteDirNonDir`).
//! Archives stream through a fixed buffer; nothing holds a whole file.

use std::collections::HashMap;
use std::ffi::CString;
use std::ffi::OsStr;
use std::io;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;

const BLOCK: usize = 512;

/// An entry's type, as its typeflag byte names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Regular,
    Link,
    Symlink,
    Char,
    Block,
    Dir,
    Fifo,
    Other(u8),
}

impl Kind {
    fn from_flag(flag: u8) -> Kind {
        match flag {
            b'0' | 0 | b'7' => Kind::Regular,
            b'1' => Kind::Link,
            b'2' => Kind::Symlink,
            b'3' => Kind::Char,
            b'4' => Kind::Block,
            b'5' => Kind::Dir,
            b'6' => Kind::Fifo,
            other => Kind::Other(other),
        }
    }

    fn flag(self) -> u8 {
        match self {
            Kind::Regular => b'0',
            Kind::Link => b'1',
            Kind::Symlink => b'2',
            Kind::Char => b'3',
            Kind::Block => b'4',
            Kind::Dir => b'5',
            Kind::Fifo => b'6',
            Kind::Other(f) => f,
        }
    }
}

/// One archive entry's header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub name: Vec<u8>,
    pub linkname: Vec<u8>,
    pub kind: Kind,
    /// Permission, set-ID and sticky bits.
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub size: u64,
    pub mtime: (i64, u32),
    pub atime: Option<(i64, u32)>,
    pub devmajor: u64,
    pub devminor: u64,
    /// `SCHILY.xattr.` PAX records.
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

fn read_full(src: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut have = 0;
    while have < buf.len() {
        match src.read(&mut buf[have..]) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(have)
}

fn number(field: &[u8]) -> io::Result<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        let mut v: u64 = u64::from(field[0] & 0x7f);
        for b in &field[1..] {
            v = v.checked_mul(256).and_then(|x| x.checked_add(u64::from(*b))).ok_or_else(|| invalid("archive/tar: invalid tar header"))?;
        }
        return Ok(v);
    }
    let text: Vec<u8> = field.iter().copied().skip_while(|b| *b == b' ' || *b == 0).take_while(|b| *b != b' ' && *b != 0).collect();
    if text.is_empty() {
        return Ok(0);
    }
    let s = std::str::from_utf8(&text).map_err(|_| invalid("archive/tar: invalid tar header"))?;
    u64::from_str_radix(s, 8).map_err(|_| invalid("archive/tar: invalid tar header"))
}

fn cstr(field: &[u8]) -> Vec<u8> {
    field.iter().copied().take_while(|b| *b != 0).collect()
}

fn pax_time(value: &str) -> Option<(i64, u32)> {
    let (s, f) = value.split_once('.').unwrap_or((value, ""));
    let secs: i64 = s.parse().ok()?;
    let digits: String = f.chars().take(9).collect();
    let nanos: u32 = if digits.is_empty() { 0 } else { format!("{digits:0<9}").parse().ok()? };
    Some((secs, nanos))
}

/// A streaming tar reader: [`Reader::next`] gives each header, and the
/// reader itself reads that entry's data. As Go's reader does, an archive
/// that ends inside the padding after an entry's data ends there.
pub struct Reader<R> {
    inner: R,
    left: u64,
    pad: u64,
    done: bool,
}

impl<R> std::fmt::Debug for Reader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").field("left", &self.left).field("done", &self.done).finish()
    }
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R) -> Self {
        Reader { inner, left: 0, pad: 0, done: false }
    }

    fn skip(&mut self, mut n: u64) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        while n > 0 {
            let want = n.min(buf.len() as u64) as usize;
            let got = read_full(&mut self.inner, &mut buf[..want])?;
            if got < want {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
            }
            n -= got as u64;
        }
        Ok(())
    }

    fn read_block(&mut self, block: &mut [u8; BLOCK]) -> io::Result<bool> {
        let got = read_full(&mut self.inner, block)?;
        if got == 0 {
            return Ok(false);
        }
        if got < BLOCK {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
        }
        Ok(true)
    }

    fn read_data(&mut self, size: u64, limit: u64) -> io::Result<Vec<u8>> {
        if size > limit {
            return Err(invalid("archive/tar: invalid tar header"));
        }
        let mut data = vec![0u8; size as usize];
        if read_full(&mut self.inner, &mut data)? < data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
        }
        self.skip((BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64)?;
        Ok(data)
    }

    /// The next entry, or `None` at the archive's end.
    pub fn next(&mut self) -> io::Result<Option<Header>> {
        if self.done {
            return Ok(None);
        }
        self.skip(self.left)?;
        self.left = 0;
        let mut pad = [0u8; BLOCK];
        let pad_len = self.pad as usize;
        self.pad = 0;
        if read_full(&mut self.inner, &mut pad[..pad_len])? < pad_len {
            self.done = true;
            return Ok(None);
        }
        let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
        let mut long_name: Option<Vec<u8>> = None;
        let mut long_link: Option<Vec<u8>> = None;
        loop {
            let mut block = [0u8; BLOCK];
            if !self.read_block(&mut block)? {
                self.done = true;
                return Ok(None);
            }
            if block.iter().all(|b| *b == 0) {
                let got = read_full(&mut self.inner, &mut block)?;
                if got != 0 && got < BLOCK {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
                }
                if got == BLOCK && !block.iter().all(|b| *b == 0) {
                    return Err(invalid("archive/tar: invalid tar header"));
                }
                self.done = true;
                return Ok(None);
            }
            let stored = number(&block[148..156])?;
            let unsigned: u64 = block.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
            let signed: i64 = block.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { i64::from(*b as i8) }).sum();
            if stored != unsigned && stored as i64 != signed {
                return Err(invalid("archive/tar: invalid tar header"));
            }
            let flag = block[156];
            let size = number(&block[124..136])?;
            match flag {
                b'x' | b'g' => {
                    let data = self.read_data(size, 1 << 20)?;
                    if flag == b'x' {
                        pax.extend(parse_pax(&data)?);
                    }
                    continue;
                }
                b'L' => {
                    long_name = Some(cstr(&self.read_data(size, 1 << 20)?));
                    continue;
                }
                b'K' => {
                    long_link = Some(cstr(&self.read_data(size, 1 << 20)?));
                    continue;
                }
                b'S' => return Err(invalid("archive/tar: sparse files are not supported")),
                _ => {}
            }
            let magic = &block[257..265];
            let mut name = cstr(&block[0..100]);
            let mut atime = None;
            if &magic[..6] == b"ustar\0" {
                let prefix = cstr(&block[345..500]);
                if !prefix.is_empty() {
                    let mut full = prefix;
                    full.push(b'/');
                    full.extend_from_slice(&name);
                    name = full;
                }
            } else if magic == b"ustar  \0" {
                let a = number(&block[345..357])?;
                if a != 0 {
                    atime = Some((a as i64, 0));
                }
            }
            let mut header = Header {
                name: long_name.take().unwrap_or(name),
                linkname: long_link.take().unwrap_or_else(|| cstr(&block[157..257])),
                kind: Kind::from_flag(flag),
                mode: (number(&block[100..108])? & 0o7777) as u32,
                uid: number(&block[108..116])?,
                gid: number(&block[116..124])?,
                size,
                mtime: (number(&block[136..148])? as i64, 0),
                atime,
                devmajor: number(&block[329..337])?,
                devminor: number(&block[337..345])?,
                xattrs: Vec::new(),
            };
            for (key, value) in pax.drain(..) {
                let text = String::from_utf8_lossy(&value).into_owned();
                match key.as_str() {
                    "path" => header.name = value,
                    "linkpath" => header.linkname = value,
                    "size" => header.size = text.parse().map_err(|_| invalid("archive/tar: invalid tar header"))?,
                    "uid" => header.uid = text.parse().unwrap_or(header.uid),
                    "gid" => header.gid = text.parse().unwrap_or(header.gid),
                    "mtime" => header.mtime = pax_time(&text).unwrap_or(header.mtime),
                    "atime" => header.atime = pax_time(&text),
                    k if k.starts_with("SCHILY.xattr.") => header.xattrs.push((k.as_bytes()["SCHILY.xattr.".len()..].to_vec(), value)),
                    k if k.starts_with("GNU.sparse.") => return Err(invalid("archive/tar: sparse files are not supported")),
                    _ => {}
                }
            }
            if matches!(header.kind, Kind::Link | Kind::Symlink | Kind::Char | Kind::Block | Kind::Dir | Kind::Fifo) {
                header.size = 0;
            }
            self.left = header.size;
            self.pad = (BLOCK as u64 - header.size % BLOCK as u64) % BLOCK as u64;
            return Ok(Some(header));
        }
    }
}

impl<R: Read> Read for Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

fn parse_pax(data: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ').ok_or_else(|| invalid("archive/tar: invalid tar header"))?;
        let len: usize = std::str::from_utf8(&rest[..space]).ok().and_then(|s| s.parse().ok()).ok_or_else(|| invalid("archive/tar: invalid tar header"))?;
        if len <= space || len > rest.len() || rest[len - 1] != b'\n' {
            return Err(invalid("archive/tar: invalid tar header"));
        }
        let record = &rest[space + 1..len - 1];
        let eq = record.iter().position(|b| *b == b'=').ok_or_else(|| invalid("archive/tar: invalid tar header"))?;
        out.push((String::from_utf8_lossy(&record[..eq]).into_owned(), record[eq + 1..].to_vec()));
        rest = &rest[len..];
    }
    Ok(out)
}

/// Encodes a header as Go's writer does for `FormatPAX`: USTAR when every
/// field fits, with a PAX record header before it for what does not.
pub fn encode(h: &Header) -> Vec<u8> {
    let mut records: Vec<(String, Vec<u8>)> = Vec::new();
    let (prefix, name) = split_ustar(&h.name).unwrap_or_else(|| {
        records.push(("path".to_owned(), h.name.clone()));
        (Vec::new(), h.name.iter().copied().take(100).collect())
    });
    if h.linkname.len() > 100 || !h.linkname.is_ascii() {
        records.push(("linkpath".to_owned(), h.linkname.clone()));
    }
    let fits = |v: u64, digits: u32| v < 8u64.pow(digits);
    if !fits(h.uid, 7) {
        records.push(("uid".to_owned(), h.uid.to_string().into_bytes()));
    }
    if !fits(h.gid, 7) {
        records.push(("gid".to_owned(), h.gid.to_string().into_bytes()));
    }
    if !fits(h.size, 11) {
        records.push(("size".to_owned(), h.size.to_string().into_bytes()));
    }
    if h.mtime.0 < 0 || !fits(h.mtime.0 as u64, 11) {
        records.push(("mtime".to_owned(), h.mtime.0.to_string().into_bytes()));
    }
    for (k, v) in &h.xattrs {
        records.push((format!("SCHILY.xattr.{}", String::from_utf8_lossy(k)), v.clone()));
    }
    let mut out = Vec::new();
    if !records.is_empty() {
        records.sort_by(|a, b| a.0.cmp(&b.0));
        let mut data = Vec::new();
        for (k, v) in &records {
            let body = 1 + k.len() + 1 + v.len() + 1;
            let mut len = body + body.to_string().len();
            if len.to_string().len() != (len - body) {
                len += 1;
            }
            data.extend_from_slice(format!("{len} {k}=").as_bytes());
            data.extend_from_slice(v);
            data.push(b'\n');
        }
        let base: Vec<u8> = name.rsplit(|b| *b == b'/').find(|p| !p.is_empty()).map(<[u8]>::to_vec).unwrap_or_default();
        let mut pax_name = b"PaxHeaders.0/".to_vec();
        pax_name.extend_from_slice(&base);
        pax_name.truncate(100);
        let pax = Header { name: pax_name, linkname: Vec::new(), kind: Kind::Other(b'x'), mode: 0, uid: 0, gid: 0, size: data.len() as u64, mtime: (0, 0), atime: None, devmajor: 0, devminor: 0, xattrs: Vec::new() };
        out.extend_from_slice(&ustar_block(&pax, &[], &pax.name));
        out.extend_from_slice(&data);
        out.resize(out.len() + (BLOCK - data.len() % BLOCK) % BLOCK, 0);
    }
    out.extend_from_slice(&ustar_block(h, &prefix, &name));
    out
}

fn split_ustar(name: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if !name.is_ascii() {
        return None;
    }
    if name.len() <= 100 {
        return Some((Vec::new(), name.to_vec()));
    }
    let limit = name.len().min(156);
    let at = name[..limit].iter().rposition(|b| *b == b'/')?;
    let (prefix, rest) = (&name[..at], &name[at + 1..]);
    (!prefix.is_empty() && prefix.len() <= 155 && !rest.is_empty() && rest.len() <= 100).then(|| (prefix.to_vec(), rest.to_vec()))
}

fn ustar_block(h: &Header, prefix: &[u8], name: &[u8]) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    let put = |b: &mut [u8; BLOCK], at: usize, len: usize, value: &[u8]| {
        let n = value.len().min(len);
        b[at..at + n].copy_from_slice(&value[..n]);
    };
    let octal = |b: &mut [u8; BLOCK], at: usize, len: usize, value: u64| {
        let text = format!("{:0width$o}", value.min(8u64.pow(len as u32 - 1) - 1), width = len - 1);
        b[at..at + len - 1].copy_from_slice(text.as_bytes());
        b[at + len - 1] = 0;
    };
    put(&mut b, 0, 100, name);
    octal(&mut b, 100, 8, u64::from(h.mode));
    octal(&mut b, 108, 8, h.uid);
    octal(&mut b, 116, 8, h.gid);
    octal(&mut b, 124, 12, h.size);
    octal(&mut b, 136, 12, h.mtime.0.max(0) as u64);
    b[156] = h.kind.flag();
    put(&mut b, 157, 100, &h.linkname);
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    octal(&mut b, 329, 8, h.devmajor);
    octal(&mut b, 337, 8, h.devminor);
    put(&mut b, 345, 155, prefix);
    b[148..156].copy_from_slice(b"        ");
    let sum: u64 = b.iter().map(|x| u64::from(*x)).sum();
    let text = format!("{sum:06o}\0 ");
    b[148..156].copy_from_slice(text.as_bytes());
    b
}

/// What go-archive's `compression.Detect` finds at an archive's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compression {
    None,
    Bzip2,
    Gzip,
    Xz,
    Zstd,
}

fn detect(head: &[u8]) -> Compression {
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
        Compression::None
    }
}

/// go-archive's `DecompressStream`, which `Untar` reads an archive
/// through: plain tar as it is, gzip in this process as Go decodes it, xz
/// through the `xz`
/// executable on `PATH` as Docker runs it. Docker decompresses bzip2 and
/// zstd in process; this client has no decoder of its own for them, so it
/// runs `bzip2` or `zstd` from `PATH` the same way, and says so when
/// there is none.
pub fn decompress<R: Read + Send + 'static>(mut src: R) -> io::Result<Box<dyn Read + Send>> {
    let mut head = Vec::with_capacity(10);
    while head.len() < 10 {
        let mut buf = [0u8; 10];
        let n = match src.read(&mut buf[..10 - head.len()]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let kind = detect(&head);
    let stream = io::Cursor::new(head).chain(src);
    match kind {
        Compression::None => Ok(Box::new(stream)),
        Compression::Gzip => Ok(Box::new(super::inflate::Gunzip::new(stream)?)),
        Compression::Xz => Ok(Box::new(Filter::spawn("xz", stream).map_err(|e| missing("xz", e, None))?)),
        Compression::Bzip2 => Ok(Box::new(Filter::spawn("bzip2", stream).map_err(|e| missing("bzip2", e, Some("bzip2")))?)),
        Compression::Zstd => Ok(Box::new(Filter::spawn("zstd", stream).map_err(|e| missing("zstd", e, Some("zstd")))?)),
    }
}

/// The error for a decompressor that could not start: Go's `exec` words
/// for one that is not on `PATH`, and for `bzip2` and `zstd`, which Docker
/// decodes itself, what this client lacks.
fn missing(program: &str, e: io::Error, in_docker: Option<&str>) -> io::Error {
    if e.kind() != io::ErrorKind::NotFound {
        return e;
    }
    let exec = format!("exec: \"{program}\": executable file not found in $PATH");
    match in_docker {
        None => io::Error::other(exec),
        Some(format) => io::Error::other(format!("ctrs client decompresses a {format} archive from the engine with {program} on PATH, and there is none ({exec}); it does not fall back to Docker")),
    }
}

/// `PROGRAM -d -c -q` with the archive on its standard input, as
/// go-archive's `cmdStream` runs `xz`: its output is the archive, and a
/// failure is the exit status and what it wrote to standard error.
struct Filter {
    child: std::process::Child,
    stdout: std::process::ChildStdout,
    stderr: Option<std::thread::JoinHandle<Vec<u8>>>,
    feeder: Option<std::thread::JoinHandle<()>>,
}

impl Filter {
    fn spawn(program: &str, mut input: impl Read + Send + 'static) -> io::Result<Filter> {
        use std::process::Stdio;
        let mut child = std::process::Command::new(program).args(["-d", "-c", "-q"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(io::Error::other(format!("{program}: no pipes")));
        };
        let feeder = std::thread::spawn(move || {
            let _ = io::copy(&mut input, &mut stdin);
        });
        let stderr = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            text
        });
        Ok(Filter { child, stdout, stderr: Some(stderr), feeder: Some(feeder) })
    }
}

impl Read for Filter {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        let status = self.child.wait()?;
        let text = self.stderr.take().and_then(|t| t.join().ok()).unwrap_or_default();
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
        if status.success() {
            return Ok(0);
        }
        let code = status.code().map_or_else(|| "signal".to_owned(), |c| format!("exit status {c}"));
        Err(io::Error::other(format!("{code}: {}", String::from_utf8_lossy(&text))))
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The end of an archive: two zero blocks.
pub const TRAILER: [u8; BLOCK * 2] = [0; BLOCK * 2];

/// go-archive's `newNameRebaser`: a leading `old` component becomes `new`.
#[derive(Clone, Debug)]
pub struct Rebase {
    old: Vec<u8>,
    new: Vec<u8>,
}

impl Rebase {
    pub fn new(old: &[u8], new: &[u8]) -> Rebase {
        let trim = |s: &[u8]| {
            let mut v = s.to_vec();
            while v.last() == Some(&b'/') {
                v.pop();
            }
            v
        };
        Rebase { old: trim(old), new: trim(new) }
    }

    pub fn apply(&self, name: &[u8]) -> Vec<u8> {
        if self.old.is_empty() {
            let name: Vec<u8> = name.iter().copied().skip_while(|b| *b == b'/').collect();
            if self.new.is_empty() {
                return name;
            }
            let mut out = self.new.clone();
            out.push(b'/');
            out.extend_from_slice(&name);
            return out;
        }
        match name.strip_prefix(self.old.as_slice()) {
            Some(suffix) if suffix.is_empty() || suffix[0] == b'/' => {
                let mut out = self.new.clone();
                out.extend_from_slice(suffix);
                out
            }
            _ => name.to_vec(),
        }
    }
}

/// A walk of one local file or directory as `TarWithOptions` with one
/// include and its rebase: entries in `WalkDir`'s lexical order, symlinks
/// archived as links, hard links after the first as links to it, and only
/// `security.capability` among extended attributes. Each name passes
/// through `rebases` in order. It reads as the archive bytes.
pub struct TarStream {
    pending: Vec<(PathBuf, Vec<u8>)>,
    buffer: Vec<u8>,
    at: usize,
    /// The entry's data still to send, and its size in the header.
    file: Option<(std::fs::File, u64, u64)>,
    seen: HashMap<(u64, u64), Vec<u8>>,
    rebases: Vec<Rebase>,
    finished: bool,
    /// Entries left out, with go-archive's log text.
    pub skipped: Vec<String>,
}

impl std::fmt::Debug for TarStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TarStream").field("pending", &self.pending.len()).field("finished", &self.finished).finish()
    }
}

impl TarStream {
    /// Archives `dir/include` (`include` may be `.`) under the name
    /// `include`, renamed by each of `rebases`.
    pub fn new(dir: &Path, include: &[u8], rebases: Vec<Rebase>) -> TarStream {
        let path = if include == b"." { dir.to_path_buf() } else { dir.join(OsStr::from_bytes(include)) };
        TarStream { pending: vec![(path, include.to_vec())], buffer: Vec::new(), at: 0, file: None, seen: HashMap::new(), rebases, finished: false, skipped: Vec::new() }
    }

    fn refill(&mut self) -> io::Result<bool> {
        self.buffer.clear();
        self.at = 0;
        while let Some((path, rel)) = self.pending.pop() {
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    self.skipped.push(format!("Tar: Can't stat file {} to tar: {}", path.display(), super::super::errno_text(&e)));
                    continue;
                }
            };
            let ft = meta.file_type();
            if ft.is_dir() {
                let mut children: Vec<PathBuf> = match std::fs::read_dir(&path) {
                    Ok(entries) => entries.filter_map(|e| e.ok().map(|e| e.path())).collect(),
                    Err(e) => {
                        self.skipped.push(format!("Tar: Can't stat file {} to tar: {}", path.display(), super::super::errno_text(&e)));
                        Vec::new()
                    }
                };
                children.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
                for child in children {
                    let mut child_rel = rel.clone();
                    child_rel.push(b'/');
                    child_rel.extend_from_slice(child.file_name().map(OsStrExt::as_bytes).unwrap_or_default());
                    self.pending.push((child, child_rel));
                }
            }
            if let Some(header) = self.header(&path, &rel, &meta)? {
                self.buffer = encode(&header);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn header(&mut self, path: &Path, rel: &[u8], meta: &std::fs::Metadata) -> io::Result<Option<Header>> {
        let ft = meta.file_type();
        use std::os::unix::fs::FileTypeExt;
        let kind = if ft.is_dir() {
            Kind::Dir
        } else if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_file() {
            Kind::Regular
        } else if ft.is_char_device() {
            Kind::Char
        } else if ft.is_block_device() {
            Kind::Block
        } else if ft.is_fifo() {
            Kind::Fifo
        } else {
            self.skipped.push(format!("Can't add file {} to tar: archive/tar: sockets not supported", path.display()));
            return Ok(None);
        };
        let mut name = rel.to_vec();
        for r in &self.rebases {
            name = r.apply(&name);
        }
        if kind == Kind::Dir && !name.ends_with(b"/") {
            name.push(b'/');
        }
        let linkname = if kind == Kind::Symlink { std::fs::read_link(path)?.into_os_string().into_vec() } else { Vec::new() };
        let mut header = Header {
            name,
            linkname,
            kind,
            mode: meta.mode() & 0o7777,
            uid: u64::from(meta.uid()),
            gid: u64::from(meta.gid()),
            size: if kind == Kind::Regular { meta.len() } else { 0 },
            mtime: (meta.mtime(), 0),
            atime: None,
            devmajor: 0,
            devminor: 0,
            xattrs: Vec::new(),
        };
        if matches!(kind, Kind::Char | Kind::Block) {
            let rdev = meta.rdev();
            header.devmajor = u64::from(major(rdev));
            header.devminor = u64::from(minor(rdev));
        }
        if let Some(cap) = get_xattr(path, b"security.capability") {
            let mut cap = cap;
            if cap.len() > 3 && cap[3] == 3 {
                cap[3] = 2;
                cap.truncate(20);
            }
            header.xattrs.push((b"security.capability".to_vec(), cap));
        }
        if kind != Kind::Dir && meta.nlink() > 1 {
            let key = (meta.dev(), meta.ino());
            if let Some(first) = self.seen.get(&key) {
                header.kind = Kind::Link;
                header.linkname = first.clone();
                header.size = 0;
            } else {
                self.seen.insert(key, header.name.clone());
            }
        }
        if header.kind == Kind::Regular && header.size > 0 {
            match std::fs::File::open(path) {
                Ok(f) => self.file = Some((f, header.size, header.size)),
                Err(e) => {
                    self.skipped.push(format!("Can't add file {} to tar: open {}: {}", path.display(), path.display(), super::super::errno_text(&e)));
                    return Ok(None);
                }
            }
        }
        Ok(Some(header))
    }
}

trait IntoVec {
    fn into_vec(self) -> Vec<u8>;
}

impl IntoVec for std::ffi::OsString {
    fn into_vec(self) -> Vec<u8> {
        std::os::unix::ffi::OsStringExt::into_vec(self)
    }
}

impl Read for TarStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.at < self.buffer.len() {
                let n = buf.len().min(self.buffer.len() - self.at);
                buf[..n].copy_from_slice(&self.buffer[self.at..self.at + n]);
                self.at += n;
                return Ok(n);
            }
            if let Some((file, left, size)) = self.file.as_mut() {
                let pad = ((BLOCK as u64 - *size % BLOCK as u64) % BLOCK as u64) as usize;
                if *left > 0 {
                    let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                    let n = file.read(&mut buf[..want])?;
                    if n > 0 {
                        *left -= n as u64;
                        return Ok(n);
                    }
                    self.buffer = vec![0; usize::try_from(*left).unwrap_or(0) + pad];
                } else {
                    self.buffer = vec![0; pad];
                }
                self.at = 0;
                self.file = None;
                continue;
            }
            if self.finished {
                return Ok(0);
            }
            if !self.refill()? {
                self.finished = true;
                self.buffer = TRAILER.to_vec();
                self.at = 0;
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn major(dev: u64) -> u32 {
    ((dev >> 24) & 0xff) as u32
}

#[cfg(target_os = "macos")]
fn minor(dev: u64) -> u32 {
    (dev & 0xff_ffff) as u32
}

#[cfg(target_os = "linux")]
fn major(dev: u64) -> u32 {
    libc::major(dev)
}

#[cfg(target_os = "linux")]
fn minor(dev: u64) -> u32 {
    libc::minor(dev)
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid("path holds a NUL byte"))
}

fn get_xattr(path: &Path, name: &[u8]) -> Option<Vec<u8>> {
    let p = c_path(path).ok()?;
    let n = CString::new(name).ok()?;
    let mut buf = vec![0u8; 256];
    #[cfg(target_os = "macos")]
    // SAFETY: p and n are NUL-terminated; buf is valid for buf.len() bytes.
    let got = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, libc::XATTR_NOFOLLOW) };
    #[cfg(target_os = "linux")]
    // SAFETY: p and n are NUL-terminated; buf is valid for buf.len() bytes.
    let got = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if got < 0 {
        return None;
    }
    buf.truncate(got as usize);
    Some(buf)
}

fn set_xattr(path: &Path, name: &[u8], value: &[u8]) -> io::Result<()> {
    let p = c_path(path)?;
    let n = CString::new(name).map_err(|_| invalid("attribute name holds a NUL byte"))?;
    #[cfg(target_os = "macos")]
    // SAFETY: p and n are NUL-terminated; value is valid for value.len() bytes.
    let r = unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0, libc::XATTR_NOFOLLOW) };
    #[cfg(target_os = "linux")]
    // SAFETY: p and n are NUL-terminated; value is valid for value.len() bytes.
    let r = unsafe { libc::lsetxattr(p.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_times(path: &Path, atime: (i64, u32), mtime: (i64, u32), follow: bool) -> io::Result<()> {
    let p = c_path(path)?;
    let spec = |(s, n): (i64, u32)| libc::timespec { tv_sec: s as libc::time_t, tv_nsec: n as _ };
    let times = [spec(atime), spec(mtime)];
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: p is NUL-terminated and times holds the two timespecs utimensat reads.
    if unsafe { libc::utimensat(libc::AT_FDCWD, p.as_ptr(), times.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn path_error(op: &str, path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{op} {}: {}", path.display(), super::super::errno_text(e)))
}

/// `os.Root`'s resolution of `rel` inside `root`: every directory on the
/// way may be a symbolic link, followed within the root; one that leads
/// out of it fails. The last component is not followed.
fn resolve_in_root(root: &Path, rel: &[u8]) -> io::Result<PathBuf> {
    let escape = || io::Error::other(format!("openat {}: path escapes from parent", String::from_utf8_lossy(rel)));
    let mut parts: Vec<Vec<u8>> = rel.split(|b| *b == b'/').filter(|p| !p.is_empty() && *p != b".").map(<[u8]>::to_vec).collect();
    let Some(last) = parts.pop() else { return Ok(root.to_path_buf()) };
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut queue: std::collections::VecDeque<Vec<u8>> = parts.into();
    let mut hops = 0;
    while let Some(part) = queue.pop_front() {
        if part == b".." {
            if stack.pop().is_none() {
                return Err(escape());
            }
            continue;
        }
        let mut here = root.to_path_buf();
        for s in &stack {
            here.push(OsStr::from_bytes(s));
        }
        here.push(OsStr::from_bytes(&part));
        match std::fs::symlink_metadata(&here) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return Err(io::Error::other(format!("openat {}: too many levels of symbolic links", String::from_utf8_lossy(rel))));
                }
                let target = std::fs::read_link(&here)?.into_os_string().into_vec();
                if target.starts_with(b"/") {
                    return Err(escape());
                }
                let mut next: std::collections::VecDeque<Vec<u8>> = target.split(|b| *b == b'/').filter(|p| !p.is_empty() && *p != b".").map(<[u8]>::to_vec).collect();
                next.append(&mut queue);
                queue = next;
            }
            _ => stack.push(part),
        }
    }
    let mut out = root.to_path_buf();
    for s in &stack {
        out.push(OsStr::from_bytes(s));
    }
    out.push(OsStr::from_bytes(&last));
    Ok(out)
}

/// go-archive's `Unpack` into `dest` with `NoLchown` and
/// `NoOverwriteDirNonDir`: names cleaned and kept inside `dest`, missing
/// parents made, an existing entry replaced unless that would turn a
/// directory into a file or back, modes, times and extended attributes
/// set, ownership left to the user running the client. Each name passes
/// through `rebases` first.
pub fn unpack(src: impl Read, dest: &Path, rebases: &[Rebase]) -> io::Result<()> {
    let mut reader = Reader::new(src);
    let mut dirs: Vec<(PathBuf, Header)> = Vec::new();
    while let Some(mut header) = reader.next()? {
        for r in rebases {
            header.name = r.apply(&header.name);
            if header.kind == Kind::Link {
                header.linkname = r.apply(&header.linkname);
            }
        }
        let original = header.name.clone();
        let trimmed: Vec<u8> = header.name.iter().copied().skip_while(|b| *b == b'/').collect();
        let cleaned = clean(&trimmed);
        if cleaned == b"." {
            continue;
        }
        if cleaned == b".." || cleaned.starts_with(b"../") {
            return Err(io::Error::other(format!("invalid entry name {:?}", String::from_utf8_lossy(&original))));
        }
        let path = resolve_in_root(dest, &cleaned)?;
        if let Ok(existing) = std::fs::symlink_metadata(&path) {
            let is_dir = existing.is_dir();
            if is_dir && header.kind != Kind::Dir {
                return Err(io::Error::other(format!("cannot overwrite directory {:?} with non-directory {:?}", String::from_utf8_lossy(&cleaned), dest.display().to_string())));
            }
            if !is_dir && header.kind == Kind::Dir {
                return Err(io::Error::other(format!("cannot overwrite non-directory {:?} with directory {:?}", String::from_utf8_lossy(&cleaned), dest.display().to_string())));
            }
            if !is_dir {
                std::fs::remove_file(&path).map_err(|e| path_error("unlinkat", &path, &e))?;
            }
        }
        if let Some(parent) = path.parent()
            && std::fs::symlink_metadata(parent).is_err()
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o755).create(parent).map_err(|e| path_error("mkdirat", parent, &e))?;
        }
        create(&mut reader, &path, &header, dest)?;
        if header.kind == Kind::Dir {
            dirs.push((path, header));
        }
    }
    for (path, header) in dirs {
        let atime = header.atime.filter(|a| *a > header.mtime).unwrap_or(header.mtime);
        set_times(&path, atime, header.mtime, true).map_err(|e| path_error("utimensat", &path, &e))?;
    }
    Ok(())
}

/// Go's `path.Clean` for a relative name.
fn clean(name: &[u8]) -> Vec<u8> {
    let mut out: Vec<&[u8]> = Vec::new();
    for part in name.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if out.last().is_some_and(|p| *p != b"..") {
                    out.pop();
                } else {
                    out.push(part);
                }
            }
            p => out.push(p),
        }
    }
    if out.is_empty() {
        return b".".to_vec();
    }
    out.join(&b'/')
}

fn create<R: Read>(reader: &mut Reader<R>, path: &Path, h: &Header, dest: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::OpenOptionsExt;
    let perm = h.mode & 0o777;
    let mut link_target = None;
    match h.kind {
        Kind::Dir => {
            if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
                std::fs::DirBuilder::new().mode(perm).create(path).map_err(|e| path_error("mkdirat", path, &e))?;
            }
        }
        Kind::Regular => {
            let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(perm).open(path).map_err(|e| path_error("openat", path, &e))?;
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                io::Write::write_all(&mut file, &buf[..n])?;
            }
        }
        Kind::Char | Kind::Block | Kind::Fifo => {
            let kind = match h.kind {
                Kind::Char => libc::S_IFCHR,
                Kind::Block => libc::S_IFBLK,
                _ => libc::S_IFIFO,
            };
            let p = c_path(path)?;
            let dev = libc::makedev(h.devmajor as _, h.devminor as _);
            // SAFETY: p is NUL-terminated; mknod reads its arguments only.
            if unsafe { libc::mknod(p.as_ptr(), (kind as libc::mode_t) | (h.mode & 0o7777) as libc::mode_t, dev) } != 0 {
                return Err(path_error("mknodat", path, &io::Error::last_os_error()));
            }
        }
        Kind::Link => {
            let target = resolve_in_root(dest, &clean(&h.linkname.iter().copied().skip_while(|b| *b == b'/').collect::<Vec<_>>()))?;
            std::fs::hard_link(&target, path).map_err(|e| path_error("linkat", path, &e))?;
            link_target = Some(target);
        }
        Kind::Symlink => {
            std::os::unix::fs::symlink(OsStr::from_bytes(&h.linkname), path).map_err(|e| path_error("symlinkat", path, &e))?;
        }
        Kind::Other(b'g') => return Ok(()),
        Kind::Other(flag) => return Err(io::Error::other(format!("unhandled tar header type {flag}"))),
    }
    let mut ignored = Vec::new();
    for (name, value) in &h.xattrs {
        if let Err(e) = set_xattr(path, name, value) {
            if e.raw_os_error() == Some(libc::EPERM) {
                ignored.push(e.to_string());
                continue;
            }
            return Err(e);
        }
    }
    if !ignored.is_empty() {
        super::super::log::warn("ignored xattrs in archive: underlying filesystem doesn't support them", &[("errors", &format!("[{}]", ignored.join(" ")))]);
    }
    let target_is_symlink = link_target.as_ref().is_some_and(|t| std::fs::symlink_metadata(t).is_ok_and(|m| m.file_type().is_symlink()));
    if h.kind != Kind::Symlink && !target_is_symlink {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(h.mode & 0o7777)).map_err(|e| path_error("fchmodat2", path, &e))?;
    }
    let atime = h.atime.filter(|a| *a > h.mtime).unwrap_or(h.mtime);
    match h.kind {
        Kind::Symlink => set_times(path, atime, h.mtime, false).map_err(|e| path_error("utimensat", path, &e))?,
        Kind::Link if target_is_symlink => {}
        _ => set_times(path, atime, h.mtime, true).map_err(|e| path_error("utimensat", path, &e))?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ctrs-tar-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_tree_round_trips_with_links_modes_and_times() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("round");
        let src = root.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/data"), vec![b'z'; 70_000]).unwrap();
        std::fs::set_permissions(src.join("sub/data"), std::fs::Permissions::from_mode(0o4751)).unwrap();
        std::fs::hard_link(src.join("sub/data"), src.join("hard")).unwrap();
        std::os::unix::fs::symlink("sub/data", src.join("link")).unwrap();
        let long = "d".repeat(120);
        std::fs::create_dir_all(src.join(&long)).unwrap();
        std::fs::write(src.join(&long).join("f"), b"x").unwrap();
        set_times(&src.join("sub/data"), (1_000_000_000, 0), (1_000_000_000, 0), true).unwrap();
        let mut archive = Vec::new();
        TarStream::new(&root, b"src", vec![Rebase::new(b"src", b"copy")]).read_to_end(&mut archive).unwrap();
        assert_eq!(archive.len() % BLOCK, 0);
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        unpack(&archive[..], &dest, &[]).unwrap();
        let copy = dest.join("copy");
        assert_eq!(std::fs::read(copy.join("sub/data")).unwrap().len(), 70_000);
        let meta = std::fs::metadata(copy.join("sub/data")).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o4751);
        assert_eq!(meta.mtime(), 1_000_000_000);
        assert_eq!(std::fs::read_link(copy.join("link")).unwrap(), Path::new("sub/data"));
        assert_eq!(std::fs::metadata(copy.join("hard")).unwrap().ino(), std::fs::metadata(copy.join("sub/data")).unwrap().ino());
        assert_eq!(std::fs::read(copy.join(&long).join("f")).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extraction_stays_inside_the_destination() {
        let root = scratch("escape");
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::os::unix::fs::symlink("/", dest.join("out")).unwrap();
        let entry = |name: &[u8], kind: Kind, link: &[u8]| Header { name: name.to_vec(), linkname: link.to_vec(), kind, mode: 0o644, uid: 0, gid: 0, size: 0, mtime: (0, 0), atime: None, devmajor: 0, devminor: 0, xattrs: Vec::new() };
        for (header, want) in [(entry(b"../x", Kind::Regular, b""), "invalid entry name \"../x\""), (entry(b"out/etc/x", Kind::Regular, b""), "openat out/etc/x: path escapes from parent")] {
            let mut archive = encode(&header);
            archive.extend_from_slice(&TRAILER);
            let e = unpack(&archive[..], &dest, &[]).unwrap_err();
            assert_eq!(e.to_string(), want);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rebasing_follows_go_archive() {
        assert_eq!(Rebase::new(b"src", b"dst").apply(b"src/a"), b"dst/a");
        assert_eq!(Rebase::new(b"src", b"dst").apply(b"srcx/a"), b"srcx/a");
        assert_eq!(Rebase::new(b"", b"dst").apply(b"/a"), b"dst/a");
        assert_eq!(Rebase::new(b"a/", b"").apply(b"a/b"), b"/b");
    }
}
