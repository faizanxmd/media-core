use super::Source;
use crate::error::{Error, Result};

/// A cursor over a `ByteSource` with a read buffer, for parsers.
///
/// Parsing reads many small fields; the buffer turns them into a few large source reads.
/// `seek` inside the buffered window is free, so a parser can look back a little.
pub struct Reader {
    src: Source,
    pos: u64,
    buf: Vec<u8>,
    /// File offset of `buf[0]`.
    buf_at: u64,
    /// Valid bytes in `buf`.
    buf_len: usize,
    chunk: usize,
    /// The source was told reading goes on in order from around here (`jump`), and no
    /// one-off `seek` has moved away since.
    in_run: bool,
}

impl Reader {
    pub fn new(src: Source) -> Reader {
        Reader::with_chunk(src, 64 * 1024)
    }

    /// `chunk` is how much one refill asks the source for.
    pub fn with_chunk(src: Source, chunk: usize) -> Reader {
        Reader {
            src,
            pos: 0,
            buf: vec![0; chunk],
            buf_at: 0,
            buf_len: 0,
            chunk,
            in_run: false,
        }
    }

    /// A new reader of `src`, asking for as much at a time as this one.
    pub fn onto(&self, src: Source) -> Reader {
        Reader::with_chunk(src, self.chunk)
    }

    pub fn source(&self) -> &Source {
        &self.src
    }
    pub fn pos(&self) -> u64 {
        self.pos
    }
    /// The source's size, when known (a size, not a container: there is no `is_empty`).
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> Option<u64> {
        self.src.len()
    }

    /// Moves the cursor for a one-off read elsewhere (an index, a header). The source's
    /// read-ahead stays where it is.
    pub fn seek(&mut self, pos: u64) {
        self.pos = pos;
        self.in_run = false;
    }

    /// Moves the cursor to where reading will now continue in order (a seek in the film),
    /// so the source can start streaming from there.
    ///
    /// A jump inside what is buffered, in a run the source already knows about (an MP4's next
    /// sample), tells it nothing new. After a one-off `seek` it always tells: the bytes
    /// buffered then (a cluster header read to find the place) say nothing about where the
    /// source's stream is.
    pub fn jump(&mut self, pos: u64) {
        let buffered = (self.buf_at..=self.buf_at + self.buf_len as u64).contains(&pos);
        if !(self.in_run && buffered) {
            self.src.will_read(pos);
        }
        self.in_run = true;
        self.pos = pos;
    }

    /// Passes over `n` bytes: still reading on in order.
    pub fn skip(&mut self, n: u64) {
        self.pos += n;
    }

    fn buffered(&self) -> &[u8] {
        let start = (self.pos - self.buf_at) as usize;
        &self.buf[start..self.buf_len]
    }

    fn in_buffer(&self) -> bool {
        self.pos >= self.buf_at && self.pos < self.buf_at + self.buf_len as u64
    }

    fn refill(&mut self) -> Result<bool> {
        let mut got = 0;
        // One read may return less than asked; keep going until the chunk is useful.
        while got == 0 {
            let n = self.src.read_at(self.pos, &mut self.buf[..self.chunk])?;
            if n == 0 {
                return Ok(false);
            }
            got = n;
        }
        self.buf_at = self.pos;
        self.buf_len = got;
        Ok(true)
    }

    /// Fills `out` completely, or fails with `Error::Eof`.
    pub fn read_exact(&mut self, out: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            let want = out.len() - done;
            // Large reads skip the buffer and go straight into `out`.
            if !self.in_buffer() && want >= self.chunk {
                let n = self.src.read_at(self.pos, &mut out[done..])?;
                if n == 0 {
                    return Err(Error::Eof);
                }
                done += n;
                self.pos += n as u64;
                continue;
            }
            if !self.in_buffer() && !self.refill()? {
                return Err(Error::Eof);
            }
            let have = self.buffered();
            let n = have.len().min(want);
            out[done..done + n].copy_from_slice(&have[..n]);
            done += n;
            self.pos += n as u64;
        }
        Ok(())
    }

    pub fn read_vec(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut v = vec![0; n];
        self.read_exact(&mut v)?;
        Ok(v)
    }

    pub fn u8(&mut self) -> Result<u8> {
        if self.in_buffer() {
            let b = self.buffered()[0];
            self.pos += 1;
            return Ok(b);
        }
        let mut b = [0];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    /// Next byte without consuming it, or `None` at the end.
    pub fn peek(&mut self) -> Result<Option<u8>> {
        if !self.in_buffer() && !self.refill()? {
            return Ok(None);
        }
        Ok(Some(self.buffered()[0]))
    }

    pub fn be(&mut self, n: usize) -> Result<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 8) | self.u8()? as u64;
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::ByteSource;
    use std::sync::Arc;

    struct Mem(Vec<u8>);
    impl ByteSource for Mem {
        fn len(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn read_at(&self, o: u64, b: &mut [u8]) -> Result<usize> {
            let o = o as usize;
            if o >= self.0.len() {
                return Ok(0);
            }
            // Hand back at most 3 bytes per call, like a slow network.
            let n = b.len().min(self.0.len() - o).min(3);
            b[..n].copy_from_slice(&self.0[o..o + n]);
            Ok(n)
        }
    }

    #[test]
    fn reads_across_short_source_reads() {
        let data: Vec<u8> = (0..=255).collect();
        let mut r = Reader::with_chunk(Arc::new(Mem(data.clone())), 8);
        assert_eq!(r.u8().unwrap(), 0);
        assert_eq!(r.read_vec(20).unwrap(), data[1..21]);
        r.seek(250);
        assert_eq!(r.be(2).unwrap(), 0xFAFB);
        assert!(matches!(r.read_vec(10), Err(Error::Eof)));
    }
}
