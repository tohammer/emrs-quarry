//! Reading a file without its long lines, those that do not fit into the searcher's buffer (module docs of
//! `src/grep/search.rs`, "Long lines"). [`find`] reads the file once and notes where they are, [`Without`] reads
//! it again with an empty line in the place of each. Neither holds a line in memory.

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

/// The lines of `text` that take more than `max` bytes with their `\n`.
pub fn find(mut text: impl BufRead, max: usize) -> Result<Vec<LongLine>> {
    let mut long = Vec::new();
    let (mut n, mut start) = (0, 0);
    loop {
        let len = text.skip_until(b'\n')?;
        if len == 0 {
            return Ok(long);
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

/// `text` with the content of each of the `long` lines left out, except a NUL byte in it: the file stays binary.
pub struct Without<'a, R> {
    text: R,
    long: &'a [LongLine],
    /// How much of `text` was read.
    at: u64,
}

impl<'a, R: BufRead> Without<'a, R> {
    pub fn new(text: R, long: &'a [LongLine]) -> Without<'a, R> {
        Without { text, long, at: 0 }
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
        self.text.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` without the lines of `found` that are longer than 4 bytes, read into a buffer of `size` bytes.
    fn without(text: &[u8], found: &[u8], size: usize) -> Result<Vec<u8>> {
        // Small, so that the lines cross its ends.
        let reader = |text| BufReader::with_capacity(3, text);
        let long = find(reader(found), 4)?;
        let mut text = Without::new(reader(text), &long);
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
        assert_eq!(without(b"a\nab", b"a\nabcdefgh\nb\n", 10).unwrap(), b"a\n");
    }
}
