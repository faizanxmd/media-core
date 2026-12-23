//! ISO BMFF boxes read from bytes already in memory: a box is a size, a four-letter type and
//! a body, and most bodies are more boxes. Header boxes (moov, moof) are small enough to read
//! whole, so everything here works on slices and never touches the source.

use crate::error::{Error, Result};

#[derive(Clone, Copy)]
pub struct Bx<'a> {
    pub kind: [u8; 4],
    pub body: &'a [u8],
}

impl<'a> Bx<'a> {
    pub fn is(&self, k: &[u8; 4]) -> bool {
        &self.kind == k
    }
    /// The first child of this type.
    pub fn child(&self, k: &[u8; 4]) -> Option<Bx<'a>> {
        children(self.body).find(|b| b.is(k))
    }
    /// The first box along a path of child types: `b.path(&[b"mdia", b"minf", b"stbl"])`.
    pub fn path(&self, ks: &[&[u8; 4]]) -> Option<Bx<'a>> {
        let mut b = *self;
        for k in ks {
            b = b.child(k)?;
        }
        Some(b)
    }
    /// A "full box" body: version, flags, then the rest.
    pub fn full(&self) -> Result<(u8, u32, Cur<'a>)> {
        let mut c = Cur::new(self.body);
        let v = c.u32()?;
        Ok(((v >> 24) as u8, v & 0x00FF_FFFF, c))
    }
}

/// The boxes inside `b`, in order. A truncated last box ends the list.
pub fn children(b: &[u8]) -> impl Iterator<Item = Bx<'_>> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let (kind, head, size) = header(&b[at.min(b.len())..])?;
        // One that says it is bigger than this machine can count ends the list too.
        let size = usize::try_from(size).ok()?;
        let end = match size {
            0 => b.len(),
            _ => at.checked_add(size)?,
        };
        if end > b.len() || size < head {
            return None;
        }
        let bx = Bx {
            kind,
            body: &b[at + head..end],
        };
        at = end;
        Some(bx)
    })
}

/// (type, header length, total size; 0 = to the end) of a box starting at `b[0]`.
pub fn header(b: &[u8]) -> Option<([u8; 4], usize, u64)> {
    if b.len() < 8 {
        return None;
    }
    let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64;
    let kind = [b[4], b[5], b[6], b[7]];
    match size {
        1 => {
            if b.len() < 16 {
                return None;
            }
            Some((kind, 16, u64::from_be_bytes(b[8..16].try_into().ok()?)))
        }
        _ => Some((kind, 8, size)),
    }
}

/// A big-endian cursor over a box body.
#[derive(Clone)]
pub struct Cur<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
    pub fn new(b: &'a [u8]) -> Cur<'a> {
        Cur { b, at: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.b.len());
        let end = end.ok_or_else(|| Error::malformed("mp4 box ends early"))?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    pub fn u32(&mut self) -> Result<u32> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    pub fn u64(&mut self) -> Result<u64> {
        let s = self.take(8)?;
        Ok(u64::from_be_bytes(s.try_into().unwrap()))
    }
    /// A 32-bit field in version 0 boxes, 64-bit in version 1.
    pub fn uv(&mut self, version: u8) -> Result<u64> {
        if version == 1 {
            self.u64()
        } else {
            self.u32().map(u64::from)
        }
    }
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        self.take(n)
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.at..];
        self.at = self.b.len();
        s
    }
    pub fn left(&self) -> usize {
        self.b.len() - self.at
    }
}

/// A box with this body, for tests that build files.
#[cfg(test)]
pub fn mk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_nested_boxes() {
        let inner = [mk(b"aaaa", b"12"), mk(b"bbbb", b"345")].concat();
        let outer = mk(b"moov", &inner);
        let top: Vec<_> = children(&outer).collect();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].child(b"bbbb").unwrap().body, b"345");
        assert!(top[0].child(b"cccc").is_none());
    }

    #[test]
    fn stops_at_truncated_box() {
        let mut b = mk(b"aaaa", b"12");
        b.extend_from_slice(&[0, 0, 0, 50, b'x', b'x', b'x', b'x', 1]);
        assert_eq!(children(&b).count(), 1);
    }
}
