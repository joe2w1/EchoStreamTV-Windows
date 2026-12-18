//! Guide and playlist files that arrive compressed without a `Content-Encoding` header: a
//! `.xml.gz`, `.xml.xz` or `.m3u.gz` served as a plain file, or opened from disk (P4-14). Their
//! first bytes say which; one layer is unwrapped, streaming, and anything else passes through.

use std::io::{BufRead, BufReader, Chain, Cursor, Read};

use bzip2::read::MultiBzDecoder;
use flate2::read::MultiGzDecoder;
use xz2::read::XzDecoder;

const BUF: usize = 64 * 1024;
const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
const XZ_MAGIC: &[u8] = &[0xfd, b'7', b'z', b'X', b'Z', 0x00];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Xz,
    Bzip2,
}

/// The format `head` (the file's first bytes, up to 6) starts with.
pub fn sniff(head: &[u8]) -> Compression {
    if head.starts_with(GZIP_MAGIC) {
        Compression::Gzip
    } else if head.starts_with(XZ_MAGIC) {
        Compression::Xz
    } else if head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) {
        // "BZh" and the block size digit: a text file starting "BZh" would need that digit too.
        Compression::Bzip2
    } else {
        Compression::None
    }
}

type Joined<R> = Chain<Cursor<Vec<u8>>, R>;

/// A reader with its compression unwrapped. An enum rather than a `Box<dyn BufRead>`, so the
/// parsers' inner loops keep static dispatch.
pub enum Decoded<R: Read> {
    Plain(BufReader<Joined<R>>),
    Gzip(BufReader<MultiGzDecoder<Joined<R>>>),
    Xz(BufReader<XzDecoder<Joined<R>>>),
    Bzip2(BufReader<MultiBzDecoder<Joined<R>>>),
}

impl<R: Read> Decoded<R> {
    pub fn compression(&self) -> Compression {
        match self {
            Decoded::Plain(_) => Compression::None,
            Decoded::Gzip(_) => Compression::Gzip,
            Decoded::Xz(_) => Compression::Xz,
            Decoded::Bzip2(_) => Compression::Bzip2,
        }
    }
}

/// Reads the first bytes of `reader` (a short first read from a slow download doesn't matter)
/// and wraps it in the decoder they call for. Concatenated gzip, xz and bzip2 streams are read
/// to the end.
pub fn decoded_reader<R: Read>(mut reader: R) -> std::io::Result<Decoded<R>> {
    let mut head = [0u8; 6];
    let mut n = 0;
    while n < head.len() {
        match reader.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let kind = sniff(&head[..n]);
    let joined = Cursor::new(head[..n].to_vec()).chain(reader);
    Ok(match kind {
        Compression::None => Decoded::Plain(BufReader::with_capacity(BUF, joined)),
        Compression::Gzip => Decoded::Gzip(BufReader::with_capacity(BUF, MultiGzDecoder::new(joined))),
        Compression::Xz => Decoded::Xz(BufReader::with_capacity(BUF, XzDecoder::new_multi_decoder(joined))),
        Compression::Bzip2 => Decoded::Bzip2(BufReader::with_capacity(BUF, MultiBzDecoder::new(joined))),
    })
}

impl<R: Read> Read for Decoded<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Decoded::Plain(r) => r.read(buf),
            Decoded::Gzip(r) => r.read(buf),
            Decoded::Xz(r) => r.read(buf),
            Decoded::Bzip2(r) => r.read(buf),
        }
    }
}

impl<R: Read> BufRead for Decoded<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Decoded::Plain(r) => r.fill_buf(),
            Decoded::Gzip(r) => r.fill_buf(),
            Decoded::Xz(r) => r.fill_buf(),
            Decoded::Bzip2(r) => r.fill_buf(),
        }
    }

    fn consume(&mut self, amt: usize) {
        match self {
            Decoded::Plain(r) => r.consume(amt),
            Decoded::Gzip(r) => r.consume(amt),
            Decoded::Xz(r) => r.consume(amt),
            Decoded::Bzip2(r) => r.consume(amt),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const TEXT: &str = "#EXTM3U\n#EXTINF:-1,One\nhttp://h/1.ts\n";

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }
    fn xz(data: &[u8]) -> Vec<u8> {
        let mut e = xz2::write::XzEncoder::new(Vec::new(), 6);
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }
    fn bz(data: &[u8]) -> Vec<u8> {
        let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }
    fn read_all(bytes: Vec<u8>) -> (Compression, String) {
        let mut d = decoded_reader(Cursor::new(bytes)).unwrap();
        let kind = d.compression();
        let mut s = String::new();
        d.read_to_string(&mut s).unwrap();
        (kind, s)
    }

    /// Hands out one byte per read, like a slow download.
    struct Trickle(Cursor<Vec<u8>>);
    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(1);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn each_format_is_recognised_and_unwrapped() {
        assert_eq!(read_all(TEXT.as_bytes().to_vec()), (Compression::None, TEXT.to_string()));
        assert_eq!(read_all(gz(TEXT.as_bytes())), (Compression::Gzip, TEXT.to_string()));
        assert_eq!(read_all(xz(TEXT.as_bytes())), (Compression::Xz, TEXT.to_string()));
        assert_eq!(read_all(bz(TEXT.as_bytes())), (Compression::Bzip2, TEXT.to_string()));
    }

    #[test]
    fn a_slow_first_read_still_finds_the_format() {
        for (bytes, kind) in [(xz(TEXT.as_bytes()), Compression::Xz), (gz(TEXT.as_bytes()), Compression::Gzip)] {
            let mut d = decoded_reader(Trickle(Cursor::new(bytes))).unwrap();
            assert_eq!(d.compression(), kind);
            let mut s = String::new();
            d.read_to_string(&mut s).unwrap();
            assert_eq!(s, TEXT);
        }
    }

    #[test]
    fn concatenated_members_are_read_to_the_end() {
        let mut two = gz(b"first,");
        two.extend(gz(b"second"));
        assert_eq!(read_all(two).1, "first,second");
        let mut two = xz(b"first,");
        two.extend(xz(b"second"));
        assert_eq!(read_all(two).1, "first,second");
    }

    #[test]
    fn short_and_lookalike_inputs_pass_through() {
        assert_eq!(read_all(Vec::new()), (Compression::None, String::new()));
        assert_eq!(read_all(b"#".to_vec()), (Compression::None, "#".to_string()));
        // "BZh" without the block-size digit is text.
        assert_eq!(read_all(b"BZh: a channel".to_vec()).0, Compression::None);
    }

    #[test]
    fn a_cut_off_compressed_file_is_an_error() {
        let full = xz(TEXT.repeat(50).as_bytes());
        let mut d = decoded_reader(Cursor::new(full[..full.len() / 2].to_vec())).unwrap();
        let mut s = String::new();
        assert!(d.read_to_string(&mut s).is_err());
        let full = gz(TEXT.repeat(50).as_bytes());
        let mut d = decoded_reader(Cursor::new(full[..full.len() / 2].to_vec())).unwrap();
        assert!(d.read_to_string(&mut String::new()).is_err());
    }
}
