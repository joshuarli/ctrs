//! Base64 as Go's `encoding/base64` has it: padded encoding in the
//! standard or URL-safe alphabet, and `StdEncoding.DecodeString`, which
//! `config.json`'s `auth` and the engine's path-stat header are read with.

const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Which of Go's padded encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alphabet {
    /// `StdEncoding`: `+` and `/`.
    Standard,
    /// `URLEncoding`: `-` and `_`, as `X-Registry-Auth` carries JSON.
    UrlSafe,
}

/// Padded base64 of `data`.
pub fn encode(data: &[u8], alphabet: Alphabet) -> String {
    let table = match alphabet {
        Alphabet::Standard => STANDARD,
        Alphabet::UrlSafe => URL_SAFE,
    };
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(table[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Go's `StdEncoding.DecodeString`: padding is required, newlines are
/// skipped, and anything else outside the alphabet fails with the offset
/// Go's `CorruptInputError` reports.
pub fn decode(text: &str) -> Result<Vec<u8>, CorruptInput> {
    let src = text.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 4 * 3);
    let mut si = 0;
    loop {
        let mut quantum = [0u8; 4];
        let mut len = 4;
        let mut j = 0;
        while j < 4 {
            if si == src.len() {
                if j == 0 {
                    return Ok(out);
                }
                return Err(CorruptInput(si - j));
            }
            let c = src[si];
            si += 1;
            if let Some(v) = STANDARD.iter().position(|a| *a == c) {
                quantum[j] = v as u8;
                j += 1;
                continue;
            }
            if c == b'\n' || c == b'\r' {
                continue;
            }
            if c != b'=' || j < 2 {
                return Err(CorruptInput(si - 1));
            }
            if j == 2 {
                si = skip_newlines(src, si);
                if si == src.len() {
                    return Err(CorruptInput(src.len()));
                }
                if src[si] != b'=' {
                    return Err(CorruptInput(si - 1));
                }
                si += 1;
            }
            si = skip_newlines(src, si);
            if si < src.len() {
                return Err(CorruptInput(si));
            }
            len = j;
            break;
        }
        let n = (u32::from(quantum[0]) << 18) | (u32::from(quantum[1]) << 12) | (u32::from(quantum[2]) << 6) | u32::from(quantum[3]);
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..len - 1]);
        if len < 4 {
            return Ok(out);
        }
    }
}

fn skip_newlines(src: &[u8], mut si: usize) -> usize {
    while si < src.len() && matches!(src[si], b'\n' | b'\r') {
        si += 1;
    }
    si
}

/// Go's `CorruptInputError`: the input byte where decoding failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CorruptInput(pub usize);

impl std::fmt::Display for CorruptInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "illegal base64 data at input byte {}", self.0)
    }
}

impl std::error::Error for CorruptInput {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_as_go_does() {
        assert_eq!(encode(b"c4user:c4pass", Alphabet::Standard), "YzR1c2VyOmM0cGFzcw==");
        assert_eq!(encode(&[0xfb, 0xff], Alphabet::Standard), "+/8=");
        assert_eq!(encode(&[0xfb, 0xff], Alphabet::UrlSafe), "-_8=");
        assert_eq!(encode(b"", Alphabet::UrlSafe), "");
        assert_eq!(decode("YzR1c2VyOmM0cGFzcw==").unwrap(), b"c4user:c4pass");
        assert_eq!(decode("YzR1\nc2Vy").unwrap(), b"c4user");
        assert_eq!(decode("").unwrap(), b"");
        assert_eq!(decode("YWJjZA=\n=").unwrap(), b"abcd");
    }

    #[test]
    fn bad_input_fails_where_go_fails() {
        for (text, at) in [("!!!!", 0), ("eyJ=YQ==", 4), ("YQ", 0), ("YWJ", 0), ("YQ=", 3), ("Y===", 1), ("YWJj=", 4), ("YQ==\nx", 5), ("YW-j", 2), ("YWJjZA", 4), ("YWJjZA=\r\n", 9), ("YQ===", 4)] {
            assert_eq!(decode(text), Err(CorruptInput(at)), "{text:?}");
        }
        assert_eq!(CorruptInput(4).to_string(), "illegal base64 data at input byte 4");
    }
}
