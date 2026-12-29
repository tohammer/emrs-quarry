//! Reading a file without its long lines, those that do not fit into the searcher's buffer (module docs of
//! `src/grep/search.rs`, "Long lines"). [`find`] reads the file once and notes where they are, [`Without`] reads
//! it again with an empty line in the place of each. Neither holds a line in memory. The second read ends where the
//! first did: what a growing file gained since may be more of its last line, and does not fit then.

use encoding_rs_io::{DecodeReaderBytes, DecodeReaderBytesBuilder};
use std::fs::File;
use std::io::{BufRead, BufReader, Error, Read, Result};

const CAPACITY: usize = 64 << 10;

/// A line that is left out. The offsets count bytes of the text as the searcher sees it, which is UTF-8 also for
/// a UTF-16 file.
#[derive(Debug, Clone, Copy)]
pub struct LongLine {
    /// Line number, counted from 1.
    pub n: u64,
    start: u64,
    /// Where its `\n` is, or its last byte when it has none.
    end: u64,
}

/// `file` from where it stands, decoded as `grep_searcher` does it: a byte order mark selects the encoding and is
/// taken off, anything else passes as it is. A read fails once `stopped` says true.
pub fn text<'a, S: Fn() -> bool>(file: &'a File, stopped: S) -> impl BufRead + use<'a, S> {
    let decoder: DecodeReaderBytes<_, Vec<u8>> = DecodeReaderBytesBuilder::new()
        .utf8_passthru(true)
        .strip_bom(true)
        .bom_override(true)
        .bom_sniffing(true)
        .build(Stoppable { file, stopped });
    BufReader::with_capacity(CAPACITY, decoder)
}

/// A long line can be a whole file of many GB, in which the searcher finds no match at which to stop.
struct Stoppable<'a, S> {
    file: &'a File,
    stopped: S,
}

impl<S: Fn() -> bool> Read for Stoppable<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if (self.stopped)() { Err(Error::other("the search was stopped")) } else { self.file.read(buf) }
    }
}

/// The lines of `text` that take more than `max` bytes with their `\n`, and the length of `text`.
pub fn find(mut text: impl BufRead, max: usize) -> Result<(Vec<LongLine>, u64)> {
    let mut long = Vec::new();
    let (mut n, mut start) = (0, 0);
    loop {
        let len = text.skip_until(b'\n')?;
        if len == 0 {
            return Ok((long, start));
        }
        n += 1;
        let next = start + len as u64;
        if len > max {
            // Of a last line without `\n` the last byte stays, as a line of this number.
            long.push(LongLine { n, start, end: next - 1 });
        }
        start = next;
    }
}

/// The first `len` bytes of `text` with the content of each of the `long` lines left out, except a NUL byte in it: the
/// file stays binary.
pub struct Without<'a, R> {
    text: R,
    long: &'a [LongLine],
    len: u64,
    /// How much of `text` was read.
    at: u64,
}

impl<'a, R: BufRead> Without<'a, R> {
    /// `long` and `len` are what [`find`] returned.
    pub fn new(text: R, long: &'a [LongLine], len: u64) -> Without<'a, R> {
        Without { text, long, len, at: 0 }
    }
}

impl<R: BufRead> Read for Without<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        /// `len`, but at most `left` bytes.
        fn within(len: usize, left: u64) -> usize {
            usize::try_from(left).map_or(len, |left| len.min(left))
        }
        if buf.is_empty() {
            return Ok(0);
        }
        while let Some(line) = self.long.first() {
            if self.at < line.start {
                let len = within(buf.len(), line.start - self.at);
                let read = self.text.read(&mut buf[..len])?;
                self.at += read as u64;
                return Ok(read);
            }
            if self.at == line.end {
                self.long = &self.long[1..];
                continue;
            }
            let chunk = self.text.fill_buf()?;
            let chunk = &chunk[..within(chunk.len(), line.end - self.at)];
            let (len, binary) = (chunk.len(), chunk.contains(&0));
            if len == 0 {
                return Ok(0);
            }
            if chunk.contains(&b'\n') {
                // The numbers of the lines after it would be wrong.
                return Err(Error::other("the file changed while it was read"));
            }
            self.text.consume(len);
            self.at += len as u64;
            if binary {
                buf[0] = 0;
                return Ok(1);
            }
        }
        let len = within(buf.len(), self.len - self.at);
        let read = self.text.read(&mut buf[..len])?;
        self.at += read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    /// `text` without the lines of `found` that are longer than 4 bytes, read into a buffer of `size` bytes.
    fn without(text: &[u8], found: &[u8], size: usize) -> Result<Vec<u8>> {
        // Small, so that the lines cross its ends.
        let reader = |text| BufReader::with_capacity(3, text);
        let (long, len) = find(reader(found), 4)?;
        all(Without::new(reader(text), &long, len), size)
    }

    /// What `text` gives, read into a buffer of `size` bytes.
    fn all(mut text: impl Read, size: usize) -> Result<Vec<u8>> {
        let (mut all, mut buf) = (Vec::new(), vec![0; size]);
        loop {
            match text.read(&mut buf)? {
                0 => return Ok(all),
                len => all.extend_from_slice(&buf[..len]),
            }
        }
    }

    #[test]
    fn long_lines_are_empty_whatever_the_reads() {
        for size in [1, 2, 7, 100] {
            let check = |text: &[u8], expected: &[u8]| {
                assert_eq!(without(text, text, size).unwrap(), expected, "{size} {}", text.escape_ascii());
            };
            check(b"", b"");
            check(b"abc\nabc", b"abc\nabc");
            check(b"abcdefgh\nabc\nabcd\n\nabcdefghi\nx\n", b"\nabc\n\n\n\nx\n");
            check(b"a\nabcdefgh", b"a\nh");
            check(b"a\nabcd\0efgh\nb\n", b"a\n\0\nb\n");
        }
    }

    #[test]
    fn a_file_that_changed_between_the_reads_is_an_error_or_ends() {
        assert!(without(b"a\nabc\ndefgh\nb\n", b"a\nabcdefgh\nb\n", 10).is_err(), "a line end in the long line");
        for size in [1, 2, 7, 100] {
            assert_eq!(without(b"a\nab", b"a\nabcdefgh\nb\n", size).unwrap(), b"a\n");
            assert_eq!(without(b"a\nabcdefgh\n", b"a\nabcdefgh\nb\nabcdefgh", size).unwrap(), b"a\n\n");
            assert_eq!(without(b"a", b"a\nabc", size).unwrap(), b"a");
        }
    }

    #[test]
    fn what_a_file_gained_between_the_reads_is_left_out() {
        for size in [1, 2, 7, 100] {
            let check = |found: &[u8], more: &[u8], expected: &[u8]| {
                let text = [found, more].concat();
                assert_eq!(without(&text, found, size).unwrap(), expected, "{size} {}", text.escape_ascii());
            };
            // More of a long last line, of one that was not long, and new lines.
            check(b"a\nabcdefgh", b"ijklmnop", b"a\nh");
            check(b"a\nabcdefgh", b"ij\nb\nabcdefgh\n", b"a\nh");
            check(b"abcdefgh\nabc", b"defgh\nb", b"\nabc");
            check(b"abcdefgh\n", b"abcdefgh\n", b"\n");
            check(b"a\nabc", b"defgh", b"a\nabc");
            check(b"", b"abcdefgh", b"");
        }
    }

    /// `quarry-grep--long-line-p` measures the same.
    #[test]
    fn byte_order_marks_that_do_not_count() {
        let t = tempfile::TempDir::new().unwrap();
        let path = t.path().join("f");
        let check = |bytes: &[u8], expected: &str| {
            std::fs::write(&path, bytes).unwrap();
            let decoded = all(text(&File::open(&path).unwrap(), || false), 100).unwrap();
            assert_eq!(decoded, expected.as_bytes(), "{}", bytes.escape_ascii());
        };
        check(b"\xef\xbb\xbfab", "ab");
        check(b"\xef\xbb\xbf\xef\xbb\xbfab", "\u{feff}ab");
        check(b"\xff\xfea\0b\0", "ab");
        check(b"\xff\xfe\xff\xfea\0b\0", "ab");
        check(b"\xfe\xff\xfe\xff\0a\0b", "ab");
        check(b"\xff\xfe\xff\xfe\xff\xfea\0b\0", "\u{feff}ab");
    }

    #[test]
    fn a_utf_16_file_that_grew_ends_where_the_first_read_did() {
        let t = tempfile::TempDir::new().unwrap();
        let path = t.path().join("f");
        let utf16 = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        for (first, more, expected) in [
            // Of the long last line its last byte stays.
            ("\u{feff}ü\nüüüü€", "üüüü\nb\n", &b"\xc3\xbc\n\xac"[..]),
            ("\u{feff}üüüü\nü", "üüüü\nb\n", b"\n\xc3\xbc"),
        ] {
            std::fs::write(&path, utf16(first)).unwrap();
            let mut file = File::options().read(true).append(true).open(&path).unwrap();
            let (long, len) = find(text(&file, || false), 4).unwrap();
            file.write_all(&utf16(more)).unwrap();
            file.rewind().unwrap();
            assert_eq!(all(Without::new(text(&file, || false), &long, len), 7).unwrap(), expected, "{first}");
        }
    }
}
