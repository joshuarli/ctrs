//! Go's `compress/gzip` reader over its `compress/flate` decompressor, as
//! go-archive decodes a gzip archive from the engine: the same header
//! checks (reserved flag bits are not refused), members read one after
//! another, and the same errors at the same points, `flate: corrupt input
//! before offset N` counting the deflate bytes read when the fault showed.

use std::io;
use std::io::BufRead;
use std::io::Read;

const MAX_CODE_LEN: usize = 16;
const MAX_NUM_LIT: usize = 286;
const MAX_NUM_DIST: usize = 30;
const NUM_CODES: usize = 19;
const END_BLOCK: usize = 256;
const CHUNK_BITS: u32 = 9;
const NUM_CHUNKS: usize = 1 << CHUNK_BITS;
const COUNT_MASK: u32 = 15;
const VALUE_SHIFT: u32 = 4;
/// The history a distance may reach back into, and how much output the
/// decompressor holds before handing it out.
const WINDOW: usize = 1 << 15;

const CODE_ORDER: [usize; NUM_CODES] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

fn header_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "gzip: invalid header")
}

fn unexpected_eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF")
}

/// `huffmanDecoder`: a lookup of the first nine bits, with link tables for
/// longer codes.
#[derive(Clone)]
struct Huffman {
    min: u32,
    chunks: Vec<u32>,
    links: Vec<Vec<u32>>,
    link_mask: u32,
}

impl Huffman {
    fn empty() -> Huffman {
        Huffman { min: 0, chunks: vec![0; NUM_CHUNKS], links: Vec::new(), link_mask: 0 }
    }

    /// `huffmanDecoder.init`: `false` for an over- or under-subscribed set
    /// of lengths, except the empty one and a single one-bit code.
    fn init(&mut self, lengths: &[usize]) -> bool {
        *self = Huffman::empty();
        let mut count = [0usize; MAX_CODE_LEN];
        let (mut min, mut max) = (0usize, 0usize);
        for &n in lengths {
            if n == 0 {
                continue;
            }
            if min == 0 || n < min {
                min = n;
            }
            max = max.max(n);
            count[n] += 1;
        }
        if max == 0 {
            return true;
        }
        let mut code = 0usize;
        let mut next = [0usize; MAX_CODE_LEN];
        for i in min..=max {
            code <<= 1;
            next[i] = code;
            code += count[i];
        }
        if code != 1 << max && !(code == 1 && max == 1) {
            return false;
        }
        self.min = min as u32;
        if max > CHUNK_BITS as usize {
            let num_links = 1usize << (max - CHUNK_BITS as usize);
            self.link_mask = (num_links - 1) as u32;
            let link = next[CHUNK_BITS as usize + 1] >> 1;
            self.links = vec![Vec::new(); NUM_CHUNKS - link];
            for j in link..NUM_CHUNKS {
                let reverse = (j as u16).reverse_bits() as usize >> (16 - CHUNK_BITS);
                let off = j - link;
                self.chunks[reverse] = ((off as u32) << VALUE_SHIFT) | (CHUNK_BITS + 1);
                self.links[off] = vec![0; num_links];
            }
        }
        for (i, &n) in lengths.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let code = next[n];
            next[n] += 1;
            let chunk = ((i as u32) << VALUE_SHIFT) | n as u32;
            let mut reverse = (code as u16).reverse_bits() as usize >> (16 - n);
            if n <= CHUNK_BITS as usize {
                let mut off = reverse;
                while off < NUM_CHUNKS {
                    self.chunks[off] = chunk;
                    off += 1 << n;
                }
            } else {
                let j = reverse & (NUM_CHUNKS - 1);
                let table = (self.chunks[j] >> VALUE_SHIFT) as usize;
                reverse >>= CHUNK_BITS;
                let mut off = reverse;
                while off < self.links[table].len() {
                    self.links[table][off] = chunk;
                    off += 1 << (n - CHUNK_BITS as usize);
                }
            }
        }
        true
    }

    /// RFC 1951's fixed literal and length code.
    fn fixed() -> Huffman {
        let mut lengths = [0usize; 288];
        lengths[..144].fill(8);
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        lengths[280..].fill(8);
        let mut h = Huffman::empty();
        h.init(&lengths);
        h
    }
}

/// Where the decompressor stands between calls.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    NextBlock,
    /// Inside a Huffman block; `fixed` for the fixed codes.
    Huffman { fixed: bool },
    /// Copying `copy_len` bytes from `copy_dist` back, then the block goes on.
    Copy { fixed: bool },
    /// Copying a stored block's `copy_len` bytes from the input.
    Stored,
    Done,
}

/// `compress/flate`'s decompressor, reading bytes one at a time from `src`
/// as Go's reads them from a `ByteReader`.
struct Flate {
    roffset: i64,
    bits: u32,
    nbits: u32,
    h1: Huffman,
    h2: Huffman,
    fixed: Huffman,
    lengths: Vec<usize>,
    codebits: [usize; NUM_CODES],
    history: Vec<u8>,
    written: usize,
    out: Vec<u8>,
    step: Step,
    final_block: bool,
    copy_len: usize,
    copy_dist: usize,
}

/// A decode failure: the error and whether it is Go's `io.EOF`.
enum Fail {
    Eof,
    Error(io::Error),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::Error(e)
    }
}

fn corrupt(offset: i64) -> Fail {
    Fail::Error(io::Error::new(io::ErrorKind::InvalidData, format!("flate: corrupt input before offset {offset}")))
}

impl Flate {
    fn new() -> Flate {
        Flate {
            roffset: 0,
            bits: 0,
            nbits: 0,
            h1: Huffman::empty(),
            h2: Huffman::empty(),
            fixed: Huffman::fixed(),
            lengths: vec![0; MAX_NUM_LIT + MAX_NUM_DIST],
            codebits: [0; NUM_CODES],
            history: vec![0; WINDOW],
            written: 0,
            out: Vec::new(),
            step: Step::NextBlock,
            final_block: false,
            copy_len: 0,
            copy_dist: 0,
        }
    }

    fn byte(src: &mut impl BufRead) -> Result<u8, Fail> {
        loop {
            let buf = match src.fill_buf() {
                Ok(buf) => buf,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Fail::Error(e)),
            };
            let Some(&b) = buf.first() else { return Err(Fail::Error(unexpected_eof())) };
            src.consume(1);
            return Ok(b);
        }
    }

    fn more_bits(&mut self, src: &mut impl BufRead) -> Result<(), Fail> {
        let c = Flate::byte(src)?;
        self.roffset += 1;
        self.bits |= u32::from(c) << self.nbits;
        self.nbits += 8;
        Ok(())
    }

    fn need(&mut self, src: &mut impl BufRead, n: u32) -> Result<(), Fail> {
        while self.nbits < n {
            self.more_bits(src)?;
        }
        Ok(())
    }

    fn take(&mut self, n: u32) -> u32 {
        let v = self.bits & ((1u32 << n) - 1);
        self.bits >>= n;
        self.nbits -= n;
        v
    }

    fn sym(&mut self, src: &mut impl BufRead, which: Table) -> Result<usize, Fail> {
        let h = match which {
            Table::Lengths | Table::Literal => &self.h1,
            Table::Distance => &self.h2,
            Table::Fixed => &self.fixed,
        };
        let mut n = h.min;
        loop {
            while self.nbits < n {
                let c = Flate::byte(src)?;
                self.roffset += 1;
                self.bits |= u32::from(c) << (self.nbits & 31);
                self.nbits += 8;
            }
            let h = match which {
                Table::Lengths | Table::Literal => &self.h1,
                Table::Distance => &self.h2,
                Table::Fixed => &self.fixed,
            };
            let mut chunk = h.chunks[(self.bits as usize) & (NUM_CHUNKS - 1)];
            n = chunk & COUNT_MASK;
            if n > CHUNK_BITS {
                chunk = h.links[(chunk >> VALUE_SHIFT) as usize][((self.bits >> CHUNK_BITS) & h.link_mask) as usize];
                n = chunk & COUNT_MASK;
            }
            if n <= self.nbits {
                if n == 0 {
                    return Err(corrupt(self.roffset));
                }
                self.bits >>= n & 31;
                self.nbits -= n;
                return Ok((chunk >> VALUE_SHIFT) as usize);
            }
        }
    }

    fn put(&mut self, b: u8) {
        self.history[self.written % WINDOW] = b;
        self.written += 1;
        self.out.push(b);
    }

    fn history_size(&self) -> usize {
        self.written.min(WINDOW)
    }

    /// Decodes until at least a window of output is waiting, the stream
    /// ends (`Fail::Eof`) or fails.
    fn fill(&mut self, src: &mut impl BufRead) -> Result<(), Fail> {
        while self.out.len() < WINDOW {
            match self.step {
                Step::Done => return Err(Fail::Eof),
                Step::NextBlock => self.next_block(src)?,
                Step::Huffman { fixed } => self.huffman(src, fixed)?,
                Step::Copy { fixed } => {
                    while self.copy_len > 0 && self.out.len() < WINDOW {
                        let b = self.history[(self.written - self.copy_dist) % WINDOW];
                        self.put(b);
                        self.copy_len -= 1;
                    }
                    if self.copy_len == 0 {
                        self.step = Step::Huffman { fixed };
                    }
                }
                Step::Stored => {
                    while self.copy_len > 0 && self.out.len() < WINDOW {
                        let b = Flate::byte(src)?;
                        self.roffset += 1;
                        self.put(b);
                        self.copy_len -= 1;
                    }
                    if self.copy_len == 0 {
                        self.finish_block();
                    }
                }
            }
        }
        Ok(())
    }

    fn finish_block(&mut self) {
        self.step = if self.final_block { Step::Done } else { Step::NextBlock };
    }

    fn next_block(&mut self, src: &mut impl BufRead) -> Result<(), Fail> {
        self.need(src, 3)?;
        self.final_block = self.take(1) == 1;
        match self.take(2) {
            0 => {
                self.bits = 0;
                self.nbits = 0;
                let mut buf = [0u8; 4];
                for b in &mut buf {
                    *b = Flate::byte(src)?;
                    self.roffset += 1;
                }
                let n = u16::from_le_bytes([buf[0], buf[1]]);
                let nn = u16::from_le_bytes([buf[2], buf[3]]);
                if nn != !n {
                    return Err(corrupt(self.roffset));
                }
                self.copy_len = usize::from(n);
                if n == 0 {
                    self.finish_block();
                } else {
                    self.step = Step::Stored;
                }
            }
            1 => self.step = Step::Huffman { fixed: true },
            2 => {
                self.read_huffman(src)?;
                self.step = Step::Huffman { fixed: false };
            }
            _ => return Err(corrupt(self.roffset)),
        }
        Ok(())
    }

    fn read_huffman(&mut self, src: &mut impl BufRead) -> Result<(), Fail> {
        self.need(src, 14)?;
        let nlit = self.take(5) as usize + 257;
        if nlit > MAX_NUM_LIT {
            return Err(corrupt(self.roffset));
        }
        let ndist = self.take(5) as usize + 1;
        if ndist > MAX_NUM_DIST {
            return Err(corrupt(self.roffset));
        }
        let nclen = self.take(4) as usize + 4;
        for &code in &CODE_ORDER[..nclen] {
            self.need(src, 3)?;
            self.codebits[code] = self.take(3) as usize;
        }
        for &code in &CODE_ORDER[nclen..] {
            self.codebits[code] = 0;
        }
        let codebits = self.codebits;
        if !self.h1.init(&codebits) {
            return Err(corrupt(self.roffset));
        }
        let n = nlit + ndist;
        let mut i = 0;
        while i < n {
            let x = self.sym(src, Table::Lengths)?;
            if x < 16 {
                self.lengths[i] = x;
                i += 1;
                continue;
            }
            let (mut rep, nb, b) = match x {
                16 => {
                    if i == 0 {
                        return Err(corrupt(self.roffset));
                    }
                    (3, 2, self.lengths[i - 1])
                }
                17 => (3, 3, 0),
                _ => (11, 7, 0),
            };
            self.need(src, nb)?;
            rep += self.take(nb) as usize;
            if i + rep > n {
                return Err(corrupt(self.roffset));
            }
            self.lengths[i..i + rep].fill(b);
            i += rep;
        }
        let lengths = self.lengths.clone();
        if !self.h1.init(&lengths[..nlit]) || !self.h2.init(&lengths[nlit..n]) {
            return Err(corrupt(self.roffset));
        }
        if (self.h1.min as usize) < lengths[END_BLOCK] {
            self.h1.min = lengths[END_BLOCK] as u32;
        }
        Ok(())
    }

    fn huffman(&mut self, src: &mut impl BufRead, fixed: bool) -> Result<(), Fail> {
        while self.out.len() < WINDOW {
            let v = self.sym(src, if fixed { Table::Fixed } else { Table::Literal })?;
            let (mut length, n) = match v {
                0..=255 => {
                    self.put(v as u8);
                    continue;
                }
                256 => {
                    self.finish_block();
                    return Ok(());
                }
                257..=264 => (v - (257 - 3), 0),
                265..=268 => (v * 2 - (265 * 2 - 11), 1),
                269..=272 => (v * 4 - (269 * 4 - 19), 2),
                273..=276 => (v * 8 - (273 * 8 - 35), 3),
                277..=280 => (v * 16 - (277 * 16 - 67), 4),
                281..=284 => (v * 32 - (281 * 32 - 131), 5),
                285 => (258, 0),
                _ => return Err(corrupt(self.roffset)),
            };
            if n > 0 {
                self.need(src, n)?;
                length += self.take(n) as usize;
            }
            let mut dist = if fixed {
                self.need(src, 5)?;
                let code = (self.take(5) << 3) as u8;
                usize::from(code.reverse_bits())
            } else {
                self.sym(src, Table::Distance)?
            };
            match dist {
                0..=3 => dist += 1,
                4..=29 => {
                    let nb = ((dist - 2) >> 1) as u32;
                    let mut extra = (dist & 1) << nb;
                    self.need(src, nb)?;
                    extra |= self.take(nb) as usize;
                    dist = (1 << (nb + 1)) + 1 + extra;
                }
                _ => return Err(corrupt(self.roffset)),
            }
            if dist > self.history_size() {
                return Err(corrupt(self.roffset));
            }
            self.copy_len = length;
            self.copy_dist = dist;
            self.step = Step::Copy { fixed };
            return Ok(());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Table {
    Lengths,
    Literal,
    Distance,
    Fixed,
}

/// `gzip.NewReader` with `multistream` on: members in turn, each checked
/// against its CRC-32 and size.
pub struct Gunzip<R> {
    src: io::BufReader<R>,
    flate: Flate,
    crc: flate2::Crc,
    /// What is decoded and not yet handed out.
    pending: Vec<u8>,
    at: usize,
    /// The error the stream ended with, once it did; Go's `io.EOF` is
    /// `None` here with `ended` set.
    error: Option<io::Error>,
    ended: bool,
}

impl<R: Read> Gunzip<R> {
    /// Reads the first member's header, as `gzip.NewReader` does.
    pub fn new(src: R) -> io::Result<Gunzip<R>> {
        let mut z = Gunzip { src: io::BufReader::new(src), flate: Flate::new(), crc: flate2::Crc::new(), pending: Vec::new(), at: 0, error: None, ended: false };
        match z.header() {
            Ok(true) => Ok(z),
            Ok(false) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF")),
            Err(e) => Err(e),
        }
    }

    /// `readHeader`: `false` when the input has ended where a member could
    /// start.
    fn header(&mut self) -> io::Result<bool> {
        let mut head = [0u8; 10];
        let got = read_full(&mut self.src, &mut head)?;
        if got == 0 {
            return Ok(false);
        }
        if got < head.len() {
            return Err(unexpected_eof());
        }
        if head[..3] != [0x1f, 0x8b, 8] {
            return Err(header_error());
        }
        let flags = head[3];
        let mut digest = flate2::Crc::new();
        digest.update(&head);
        if flags & 0x04 != 0 {
            let mut len = [0u8; 2];
            exactly(&mut self.src, &mut len)?;
            digest.update(&len);
            let mut extra = vec![0u8; usize::from(u16::from_le_bytes(len))];
            exactly(&mut self.src, &mut extra)?;
            digest.update(&extra);
        }
        for flag in [0x08, 0x10] {
            if flags & flag != 0 {
                let mut text = Vec::new();
                loop {
                    if text.len() >= 512 {
                        return Err(header_error());
                    }
                    let mut b = [0u8; 1];
                    exactly(&mut self.src, &mut b)?;
                    text.push(b[0]);
                    if b[0] == 0 {
                        break;
                    }
                }
                digest.update(&text);
            }
        }
        if flags & 0x02 != 0 {
            let mut sum = [0u8; 2];
            exactly(&mut self.src, &mut sum)?;
            if u16::from_le_bytes(sum) != digest.sum() as u16 {
                return Err(header_error());
            }
        }
        self.flate = Flate::new();
        self.crc = flate2::Crc::new();
        Ok(true)
    }

    /// Decodes more of the stream into `pending`, or records how it ended.
    fn more(&mut self) {
        self.pending.clear();
        self.at = 0;
        let result = self.flate.fill(&mut self.src);
        self.pending.append(&mut self.flate.out);
        self.crc.update(&self.pending);
        match result {
            Ok(()) => {}
            Err(Fail::Error(e)) => self.error = Some(e),
            Err(Fail::Eof) => self.end_member(),
        }
    }

    fn end_member(&mut self) {
        let mut trailer = [0u8; 8];
        if let Err(e) = exactly(&mut self.src, &mut trailer) {
            self.error = Some(e);
            return;
        }
        let digest = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        let size = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
        if digest != self.crc.sum() || size != self.crc.amount() {
            self.error = Some(io::Error::new(io::ErrorKind::InvalidData, "gzip: invalid checksum"));
            return;
        }
        match self.header() {
            Ok(true) => {}
            Ok(false) => self.ended = true,
            Err(e) => self.error = Some(e),
        }
    }
}

/// `io.ReadFull`'s count: the bytes read before the input ended.
fn read_full(src: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match src.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// `io.ReadFull` under `noEOF`: any shortfall is `unexpected EOF`.
fn exactly(src: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    if read_full(src, buf)? < buf.len() {
        return Err(unexpected_eof());
    }
    Ok(())
}

impl<R: Read> Read for Gunzip<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.at < self.pending.len() {
                let n = buf.len().min(self.pending.len() - self.at);
                buf[..n].copy_from_slice(&self.pending[self.at..self.at + n]);
                self.at += n;
                return Ok(n);
            }
            if let Some(e) = &self.error {
                return Err(io::Error::new(e.kind(), e.to_string()));
            }
            if self.ended || buf.is_empty() {
                return Ok(0);
            }
            self.more();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gzip(data: &[u8], level: u32) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn gunzip(data: &[u8]) -> (Vec<u8>, Option<String>) {
        let mut z = match Gunzip::new(data) {
            Ok(z) => z,
            Err(e) => return (Vec::new(), Some(e.to_string())),
        };
        let mut out = Vec::new();
        let error = z.read_to_end(&mut out).err().map(|e| e.to_string());
        (out, error)
    }

    #[test]
    fn members_decode_as_gos_reader_decodes_them() {
        let text: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).chain(b"hello c8\n".repeat(5000)).collect();
        for level in [0, 1, 6, 9] {
            assert_eq!(gunzip(&gzip(&text, level)), (text.clone(), None), "level {level}");
        }
        let mut two = gzip(b"one ", 6);
        two.extend(gzip(b"two", 6));
        assert_eq!(gunzip(&two), (b"one two".to_vec(), None));
        let good = gzip(b"hello c8\n", 6);
        let mut reserved = good.clone();
        reserved[3] |= 0xe0;
        assert_eq!(gunzip(&reserved), (b"hello c8\n".to_vec(), None), "Go ignores the reserved flag bits");
        let mut bad_crc = good.clone();
        let at = bad_crc.len() - 8;
        bad_crc[at] ^= 1;
        assert_eq!(gunzip(&bad_crc).1.as_deref(), Some("gzip: invalid checksum"));
        assert_eq!(gunzip(&good[..good.len() - 4]).1.as_deref(), Some("unexpected EOF"));
        assert_eq!(gunzip(&good[..5]).1.as_deref(), Some("unexpected EOF"));
        let mut trailing = good.clone();
        trailing.extend_from_slice(b"garbage!!!");
        assert_eq!(gunzip(&trailing).1.as_deref(), Some("gzip: invalid header"));
        let mut block3 = good.clone();
        block3[10] = 0x07;
        assert_eq!(gunzip(&block3).1.as_deref(), Some("flate: corrupt input before offset 1"));
    }
}
