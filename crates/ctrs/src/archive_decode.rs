use std::cell::RefCell;
use std::io;
use std::io::Read;
use std::rc::Rc;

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
}

/// The archive's first `n` bytes, which may be fewer, for
/// [`Compression::of`].
pub fn head(src: &mut dyn Read, n: usize) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(n);
    src.take(n as u64).read_to_end(&mut head)?;
    Ok(head)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Client,
    Engine,
}

/// Why an archive's tar could not be read: the decoder that ran over it
/// failed, in the words it said it with, or reading the tar did.
#[derive(Debug)]
pub enum Undecoded<E> {
    Decoder(String),
    Read(E),
}

#[derive(Debug)]
pub enum Failed {
    Io(io::Error),
}

pub type Gunzip = for<'a> fn(Box<dyn Read + 'a>) -> io::Result<Box<dyn Read + 'a>>;

pub fn decode<'a, T, E>(
    head: Vec<u8>,
    body: Box<dyn Read + 'a>,
    caller: Caller,
    gunzip: Gunzip,
    read: impl FnOnce(&mut dyn Read) -> Result<T, E>,
) -> Result<Result<T, Undecoded<E>>, Failed> {
    let compression = Compression::of(&head);
    let source_error = Rc::new(RefCell::new(None));
    let source = Source { inner: io::Cursor::new(head).chain(body), error: source_error.clone() };
    let mut stream: Box<dyn Read + 'a> = Box::new(source);
    let codec = match compression {
        Compression::Tar => None,
        Compression::Gzip => {
            let mut tar = gunzip(stream).map_err(Failed::Io)?;
            return Ok(read(&mut *tar).map_err(Undecoded::Read));
        }
        Compression::Bzip2 => Some(xsh_codec::Codec::Bzip2),
        Compression::Xz => Some(xsh_codec::Codec::Xz),
        Compression::Zstd => Some(xsh_codec::Codec::Zstd),
    };
    let Some(codec) = codec else {
        return Ok(read(&mut *stream).map_err(Undecoded::Read));
    };
    let decoder = match xsh_codec::borrowed_decoder(codec, io::BufReader::new(stream), xsh_codec::Limits::default().workspace_bytes) {
        Ok(decoder) => decoder,
        Err(e) => {
            if let Some((kind, message)) = source_error.borrow_mut().take() {
                return Err(Failed::Io(io::Error::new(kind, message)));
            }
            return Err(Failed::Io(io::Error::new(e.io_kind().unwrap_or(io::ErrorKind::InvalidData), e)));
        }
    };
    let decoder_error = Rc::new(RefCell::new(None));
    let mut tar = io::BufReader::with_capacity(64 * 1024, Decoded { inner: decoder, error: decoder_error.clone(), source_error: source_error.clone(), compression, caller });
    let result = read(&mut tar);
    if caller == Caller::Engine && let Some((kind, message)) = source_error.borrow_mut().take() {
        return Err(Failed::Io(io::Error::new(kind, message)));
    }
    if let Some(message) = decoder_error.borrow_mut().take() {
        return Ok(Err(Undecoded::Decoder(message)));
    }
    Ok(result.map_err(Undecoded::Read))
}

struct Source<R> {
    inner: R,
    error: Rc<RefCell<Option<(io::ErrorKind, String)>>>,
}

impl<R: Read> Read for Source<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).inspect_err(|e| {
            if e.kind() != io::ErrorKind::Interrupted {
                *self.error.borrow_mut() = Some((e.kind(), e.to_string()));
            }
        })
    }
}

struct Decoded<R> {
    inner: R,
    error: Rc<RefCell<Option<String>>>,
    source_error: Rc<RefCell<Option<(io::ErrorKind, String)>>>,
    compression: Compression,
    caller: Caller,
}

impl<R: Read> Read for Decoded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).inspect_err(|e| {
            if e.kind() != io::ErrorKind::Interrupted {
                let message = match (self.compression, self.caller, e.kind(), self.source_error.borrow().is_some()) {
                    (Compression::Bzip2, Caller::Engine, io::ErrorKind::UnexpectedEof, false) => "unexpected EOF".to_owned(),
                    (Compression::Xz, _, io::ErrorKind::UnexpectedEof, false) => "exit status 1: xz: (stdin): Unexpected end of input\n".to_owned(),
                    _ => e.to_string(),
                };
                *self.error.borrow_mut() = Some(message);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &[u8] = b"streaming archive fixture\n";
    const COMPRESSED: &[&[u8]] = &[
        include_bytes!("../tests/fixtures/archive-codecs/sample.bz2"),
        include_bytes!("../tests/fixtures/archive-codecs/sample.xz"),
        include_bytes!("../tests/fixtures/archive-codecs/sample.zst"),
    ];

    fn read_archive(bytes: &[u8]) -> Result<Vec<u8>, String> {
        let mut body = bytes;
        let head = head(&mut body, HEAD).map_err(|e| e.to_string())?;
        match decode(head, Box::new(body), Caller::Engine, |stream| Ok(stream), |reader| {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).map(|_| out)
        }) {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(Undecoded::Decoder(e))) => Err(e),
            Ok(Err(Undecoded::Read(e))) | Err(Failed::Io(e)) => Err(e.to_string()),
        }
    }

    #[test]
    fn compressed_members_are_streamed_and_truncation_fails() {
        for encoded in COMPRESSED {
            assert_eq!(read_archive(encoded).unwrap(), PLAIN);
            let joined = [*encoded, *encoded].concat();
            assert_eq!(read_archive(&joined).unwrap(), [PLAIN, PLAIN].concat());
            assert!(read_archive(&encoded[..encoded.len() - 1]).is_err());
            let mut corrupt = encoded.to_vec();
            let middle = corrupt.len() / 2;
            corrupt[middle] ^= 0x40;
            assert!(read_archive(&corrupt).is_err());
        }
    }

    #[test]
    fn truncated_archives_keep_engine_diagnostics() {
        let bzip2 = COMPRESSED[0];
        let xz = COMPRESSED[1];
        assert_eq!(read_archive(&bzip2[..bzip2.len() / 2]).unwrap_err(), "unexpected EOF");
        assert_eq!(read_archive(&xz[..xz.len() / 2]).unwrap_err(), "exit status 1: xz: (stdin): Unexpected end of input\n");
    }

    #[test]
    fn compressed_archive_source_errors_reach_the_caller() {
        struct Broken<'a>(&'a [u8]);
        impl Read for Broken<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::ConnectionReset, "transport reset"));
                }
                self.0.read(buf)
            }
        }
        for encoded in COMPRESSED {
            let mut source = Broken(encoded);
            let prefix = head(&mut source, HEAD).unwrap();
            let result = decode(prefix, Box::new(source), Caller::Engine, |stream| Ok(stream), |reader| io::copy(reader, &mut io::sink()));
            let error = match result {
                Err(Failed::Io(e)) | Ok(Err(Undecoded::Read(e))) => e.to_string(),
                Ok(Err(Undecoded::Decoder(e))) => e,
                Ok(Ok(_)) => panic!("source error was lost"),
            };
            assert!(error.contains("transport reset"), "{error}");
        }
    }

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
