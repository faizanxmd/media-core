//! Reading and writing single bits, as picture and sound headers are made of them.

/// Reads bits, most significant first. None: the data ends before the field does.
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Bits read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn left(&self) -> usize {
        self.data.len() * 8 - self.pos
    }

    pub fn bit(&mut self) -> Option<bool> {
        let byte = *self.data.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1 == 1;
        self.pos += 1;
        Some(v)
    }

    /// A number of `n` bits, 64 at most.
    pub fn bits(&mut self, n: u32) -> Option<u64> {
        if n > 64 || n as usize > self.left() {
            return None;
        }
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit()?);
        }
        Some(v)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        if n > self.left() {
            return None;
        }
        self.pos += n;
        Some(())
    }

    /// An Exp-Golomb number: as many zeros as it has bits after its first one, then the number.
    pub fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        Some((1u64 << zeros) - 1 + self.bits(zeros)?)
    }

    /// The same with a sign: 1, -1, 2, -2, …
    pub fn se(&mut self) -> Option<i64> {
        let k = self.ue()?;
        let half = k.div_ceil(2) as i64;
        Some(if k % 2 == 1 { half } else { -half })
    }
}

/// Writes what `BitReader` reads.
#[derive(Default)]
pub struct BitWriter {
    pub out: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    pub fn bit(&mut self, v: bool) {
        if self.bits.is_multiple_of(8) {
            self.out.push(0);
        }
        if v {
            *self.out.last_mut().expect("a byte") |= 0x80 >> (self.bits % 8);
        }
        self.bits += 1;
    }

    /// `v` in `n` bits.
    pub fn bits(&mut self, n: u32, v: u64) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 == 1);
        }
    }

    pub fn ue(&mut self, v: u64) {
        let len = 64 - (v + 1).leading_zeros();
        self.bits(len - 1, 0);
        self.bits(len, v + 1);
    }

    pub fn se(&mut self, v: i64) {
        self.ue(v.unsigned_abs() * 2 - u64::from(v > 0));
    }

    /// Bits `from..to` of `src`, as they are.
    pub fn copy(&mut self, src: &[u8], from: usize, to: usize) {
        for i in from..to {
            self.bit((src[i / 8] >> (7 - i % 8)) & 1 == 1);
        }
    }

    pub fn append(&mut self, other: &BitWriter) {
        self.copy(&other.out, 0, other.bits);
    }

    /// Zeros up to the next whole byte.
    pub fn align(&mut self) {
        while !self.bits.is_multiple_of(8) {
            self.bit(false);
        }
    }

    /// The end of an H.264 or HEVC header: a one, then zeros to the whole byte.
    pub fn finish(mut self) -> Vec<u8> {
        self.bit(true);
        self.align();
        self.out
    }
}

/// Takes out the `03` that H.264 and HEVC put into every `00 00 03`.
pub fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Puts a `03` after any two zero bytes that come before a byte of 3 or less, so nothing inside
/// a unit looks like a start code.
pub fn escape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 64 + 4);
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_round_trips() {
        let raw = [0, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 0, 0];
        let esc = escape(&raw);
        assert_eq!(
            esc,
            [0, 0, 3, 0, 0, 3, 0, 1, 0, 0, 3, 2, 0, 0, 3, 3, 0, 0, 4, 0, 0]
        );
        assert_eq!(unescape(&esc), raw);
    }

    #[test]
    fn exp_golomb_round_trips() {
        let unsigned = [0u64, 1, 2, 3, 7, 8, 255, 65_535, 1 << 31];
        let signed = [0i64, 1, -1, 2, -2, 1000, -1000];
        let mut w = BitWriter::default();
        unsigned.iter().for_each(|&v| w.ue(v));
        signed.iter().for_each(|&v| w.se(v));
        w.align();
        let mut r = BitReader::new(&w.out);
        for v in unsigned {
            assert_eq!(r.ue(), Some(v));
        }
        for v in signed {
            assert_eq!(r.se(), Some(v));
        }
    }
}
