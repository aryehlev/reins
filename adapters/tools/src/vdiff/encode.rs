//! The encodings of git's binary patches: base85 lines, zlib streams and blob identifiers.
//!
//! Binary hunks are written as git writes them (`GIT binary patch`, `literal <size>`, base85
//! lines of a zlib stream), so `git apply` accepts them. The zlib streams this crate writes use
//! *stored* (uncompressed) deflate blocks, which every zlib reads; reading supports exactly
//! those, which is what diffs produced by this crate contain. A binary hunk with compressed
//! data (written by git itself) is refused with a clear error rather than misread.

use sha1::{Digest as _, Sha1};

const ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn digit(symbol: u8) -> Option<u32> {
    ALPHABET
        .iter()
        .position(|candidate| *candidate == symbol)
        .map(|index| index as u32)
}

/// Git's blob identifier of `content`: the SHA-1 of `blob <size>\0<content>`, hexadecimal.
pub(crate) fn git_blob_id(content: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", content.len()).as_bytes());
    hasher.update(content);
    crate::fsutil::hex(&hasher.finalize())
}

/// The identifier git writes for an absent side.
pub(crate) const NULL_ID: &str = "0000000000000000000000000000000000000000";

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for byte in chunk {
            a += u32::from(*byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// A zlib stream of `data` in stored deflate blocks.
pub(crate) fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    } else {
        let chunks: Vec<&[u8]> = data.chunks(65_535).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            let last = index + 1 == chunks.len();
            out.push(u8::from(last));
            let length = chunk.len() as u16;
            out.extend_from_slice(&length.to_le_bytes());
            out.extend_from_slice(&(!length).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

/// The data of a zlib stream made of stored deflate blocks.
pub(crate) fn zlib_unstored(stream: &[u8]) -> Result<Vec<u8>, String> {
    if stream.len() < 6 {
        return Err("the zlib stream is too short".to_owned());
    }
    let (cmf, flg) = (stream[0], stream[1]);
    if cmf & 0x0f != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 || flg & 0x20 != 0 {
        return Err("the binary patch data is not a zlib stream".to_owned());
    }
    let mut position = 2;
    let mut out = Vec::new();
    loop {
        let header = *stream.get(position).ok_or("the zlib stream ends early")?;
        if (header >> 1) & 3 != 0 {
            return Err(
                "the binary patch data is compressed; only the stored (uncompressed) blocks this crate writes are supported"
                    .to_owned(),
            );
        }
        let field = |at: usize| -> Result<u16, String> {
            stream
                .get(at..at + 2)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                .ok_or_else(|| "the zlib stream ends early".to_owned())
        };
        let length = field(position + 1)?;
        if field(position + 3)? != !length {
            return Err("a stored block of the zlib stream is corrupt".to_owned());
        }
        let start = position + 5;
        let end = start + usize::from(length);
        out.extend_from_slice(stream.get(start..end).ok_or("the zlib stream ends early")?);
        position = end;
        if header & 1 == 1 {
            break;
        }
    }
    let checksum = stream
        .get(position..position + 4)
        .ok_or("the zlib stream has no checksum")?;
    if u32::from_be_bytes([checksum[0], checksum[1], checksum[2], checksum[3]]) != adler32(&out) {
        return Err("the zlib checksum does not match".to_owned());
    }
    Ok(out)
}

/// Git's base85 lines of `data`: at most 52 bytes per line, each line prefixed by its length
/// (`A`-`Z` for 1-26, `a`-`z` for 27-52). Every line ends with a line feed.
pub(crate) fn base85_lines(data: &[u8]) -> String {
    let mut out = String::new();
    for line in data.chunks(52) {
        let length = line.len() as u8;
        out.push(char::from(if length <= 26 {
            b'A' + length - 1
        } else {
            b'a' + length - 27
        }));
        for group in line.chunks(4) {
            let mut word = [0u8; 4];
            word[..group.len()].copy_from_slice(group);
            let mut value = u32::from_be_bytes(word);
            let mut symbols = [0u8; 5];
            for symbol in symbols.iter_mut().rev() {
                *symbol = ALPHABET[(value % 85) as usize];
                value /= 85;
            }
            out.extend(symbols.iter().map(|symbol| char::from(*symbol)));
        }
        out.push('\n');
    }
    out
}

/// Decode one base85 line (with its length prefix).
pub(crate) fn base85_line(line: &str) -> Result<Vec<u8>, String> {
    let bytes = line.as_bytes();
    let (first, rest) = bytes.split_first().ok_or("an empty base85 line")?;
    let length = match first {
        b'A'..=b'Z' => usize::from(first - b'A') + 1,
        b'a'..=b'z' => usize::from(first - b'a') + 27,
        _ => return Err(format!("{line:?} is not a base85 line")),
    };
    if rest.len() != length.div_ceil(4) * 5 {
        return Err(format!("the base85 line {line:?} has the wrong length"));
    }
    let mut out = Vec::with_capacity(length.div_ceil(4) * 4);
    for group in rest.chunks(5) {
        let mut value: u64 = 0;
        for symbol in group {
            let digit = digit(*symbol).ok_or_else(|| format!("{line:?} is not base85"))?;
            value = value * 85 + u64::from(digit);
        }
        let value = u32::try_from(value).map_err(|_| format!("{line:?} is not base85"))?;
        out.extend_from_slice(&value.to_be_bytes());
    }
    out.truncate(length);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_round_trip() {
        for size in [0usize, 1, 3, 4, 51, 52, 53, 200, 70_000, 140_000] {
            let data: Vec<u8> = (0..size).map(|index| (index * 7 % 256) as u8).collect();
            let stream = zlib_stored(&data);
            assert_eq!(zlib_unstored(&stream).unwrap(), data);
            let lines = base85_lines(&stream);
            let mut decoded = Vec::new();
            for line in lines.lines() {
                decoded.extend(base85_line(line).unwrap());
            }
            assert_eq!(decoded, stream);
        }
        // git's own empty literal is compressed: refused, not misread.
        let git_empty = base85_line("HcmV?d00001").unwrap();
        assert!(zlib_unstored(&git_empty)
            .unwrap_err()
            .contains("compressed"));
        assert_eq!(git_blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            git_blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
