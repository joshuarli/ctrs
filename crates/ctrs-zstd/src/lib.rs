//! Reads a zstd stream to its end. A stream may be any number of frames, and
//! a layer often is: Podman's zstd:chunked starts one with each file, and some
//! compressors that use every CPU write one for each part. The decoder alone
//! stops after the first, which reads as the end of the stream.

use std::fmt;
use std::io::{self, Read};

use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

/// The data of every frame in a zstd stream, one after another. Skippable
/// frames, which hold none, are passed over.
pub struct Decoder<R: Read> {
    at: At<R>,
}

enum At<R: Read> {
    Frame(Box<StreamingDecoder<Frame<R>, FrameDecoder>>),
    /// The end, or an error that was returned.
    End,
}

impl<R: Read> fmt::Debug for Decoder<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder").field("ended", &matches!(self.at, At::End)).finish()
    }
}

impl<R: Read> Decoder<R> {
    /// Fails for a stream that does not begin with a frame of data. The
    /// decoder reads a few bytes at a time, so `stream` should be buffered.
    pub fn new(stream: R) -> io::Result<Self> {
        let frame = next_frame(stream)?.ok_or(io::ErrorKind::UnexpectedEof)?;
        Ok(Self { at: At::Frame(Box::new(StreamingDecoder::new(frame).map_err(invalid)?)) })
    }
}

impl<R: Read> Read for Decoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let At::Frame(mut frame) = std::mem::replace(&mut self.at, At::End) else { return Ok(0) };
            let n = frame.read(buf)?;
            if n > 0 {
                self.at = At::Frame(frame);
                return Ok(n);
            }
            let (stream, decoder) = frame.into_parts();
            let Some(next) = next_frame(stream.rest)? else { return Ok(0) };
            self.at = At::Frame(Box::new(StreamingDecoder::new_with_decoder(next, decoder).map_err(invalid)?));
        }
    }
}

fn invalid(e: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("zstd: {e}"))
}

/// A frame of data from its first byte, with what follows it.
struct Frame<R> {
    magic: io::Cursor<[u8; 4]>,
    rest: R,
}

impl<R: Read> Read for Frame<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.magic.read(buf)? {
            0 => self.rest.read(buf),
            n => Ok(n),
        }
    }
}

/// The next frame of data; None at the end of the stream.
fn next_frame<R: Read>(mut stream: R) -> io::Result<Option<Frame<R>>> {
    loop {
        let mut word = Vec::with_capacity(4);
        stream.by_ref().take(4).read_to_end(&mut word)?;
        if word.is_empty() {
            return Ok(None);
        }
        let magic = word.try_into().map_err(|_| io::ErrorKind::UnexpectedEof)?;
        if u32::from_le_bytes(magic) & 0xffff_fff0 != 0x184d_2a50 {
            return Ok(Some(Frame { magic: io::Cursor::new(magic), rest: stream }));
        }
        let mut size = [0; 4];
        stream.read_exact(&mut size)?;
        let size = u64::from(u32::from_le_bytes(size));
        if io::copy(&mut stream.by_ref().take(size), &mut io::sink())? != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated zstd skippable frame"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Decoder;
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    use std::io::{self, Read};

    fn frame(data: &[u8]) -> Vec<u8> {
        compress_to_vec(data, CompressionLevel::Fastest)
    }

    fn skippable(data: &[u8]) -> Vec<u8> {
        [&0x184d_2a53u32.to_le_bytes(), &(data.len() as u32).to_le_bytes(), data].concat()
    }

    fn read(stream: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Decoder::new(stream)?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn every_frame_is_read() {
        let long: Vec<u8> = (0..300_000u32).flat_map(|n| n.to_le_bytes()).collect();
        let stream = [skippable(b"index"), frame(b"one"), frame(b""), skippable(b""), frame(&long), frame(b"three"), skippable(b"index")].concat();
        assert!(read(&stream).unwrap() == [b"one", &long[..], b"three"].concat());
    }

    #[test]
    fn a_stream_cut_anywhere_but_between_frames_is_an_error() {
        let frames = [frame(b"one"), skippable(b"index"), frame(b"two")];
        let stream = frames.concat();
        let ends: Vec<usize> = frames.iter().scan(0, |at, f| { *at += f.len(); Some(*at) }).collect();
        for cut in 0..stream.len() {
            assert_eq!(read(&stream[..cut]).is_ok(), ends.contains(&cut), "cut at {cut}");
        }
    }

    #[test]
    fn what_follows_a_frame_must_be_one() {
        assert_eq!(read(&[&frame(b"one")[..], b"garbage"].concat()).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
