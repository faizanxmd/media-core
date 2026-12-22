//! EBML, the binary format under Matroska: elements of (id, size, payload), sizes and ids
//! written as variable-length integers.

use crate::bytes::Reader;
use crate::error::{Error, Result};

/// An element's header: what it is, where its payload starts, and how long it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Element {
    pub id: u32,
    /// `None` for "unknown size" (live-written files): it runs until a sibling or parent appears.
    pub size: Option<u64>,
    /// File offset of the payload.
    pub data: u64,
}

impl Element {
    /// Offset just past the payload, when the size is known.
    pub fn end(&self) -> Option<u64> {
        self.size.map(|s| self.data + s)
    }
}

/// Reads an element id (1–4 bytes, marker bit kept, as the spec writes ids).
pub fn read_id(r: &mut Reader) -> Result<u32> {
    let b = r.u8()?;
    let len = b.leading_zeros() as usize + 1;
    if len > 4 {
        return Err(Error::malformed(format!(
            "bad element id byte {b:#04x} at {}",
            r.pos() - 1
        )));
    }
    let mut v = b as u32;
    for _ in 1..len {
        v = (v << 8) | r.u8()? as u32;
    }
    Ok(v)
}

/// Reads a size vint (1–8 bytes, marker removed). All ones means unknown.
pub fn read_size(r: &mut Reader) -> Result<Option<u64>> {
    let b = r.u8()?;
    if b == 0 {
        return Err(Error::malformed(format!(
            "bad size byte at {}",
            r.pos() - 1
        )));
    }
    let len = b.leading_zeros() as usize + 1;
    let mask = marker_mask(len);
    let mut v = (b & mask) as u64;
    let mut all_ones = (b & mask) == mask;
    for _ in 1..len {
        let x = r.u8()?;
        all_ones &= x == 0xFF;
        v = (v << 8) | x as u64;
    }
    Ok(if all_ones { None } else { Some(v) })
}

/// The value bits of a vint's first byte. An 8-byte vint (0x01) has none; `0xFF >> 8` would
/// overflow, and in release builds wrap to keeping the marker bit.
fn marker_mask(len: usize) -> u8 {
    (0xFFu16 >> len) as u8
}

/// A vint from a byte slice (block headers, lace sizes): returns (value, bytes used).
pub fn vint(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if b.len() < len {
        return None;
    }
    let mut v = (first & marker_mask(len)) as u64;
    for x in &b[1..len] {
        v = (v << 8) | *x as u64;
    }
    Some((v, len))
}

/// A signed vint (EBML lacing differences): the unsigned value minus half its range.
pub fn svint(b: &[u8]) -> Option<(i64, usize)> {
    let (v, len) = vint(b)?;
    let bias = (1i64 << (7 * len - 1)) - 1;
    Some((v as i64 - bias, len))
}

pub fn header(r: &mut Reader) -> Result<Element> {
    let id = read_id(r)?;
    let size = read_size(r)?;
    Ok(Element {
        id,
        size,
        data: r.pos(),
    })
}

fn need(e: &Element, max: u64) -> Result<u64> {
    match e.size {
        Some(s) if s <= max => Ok(s),
        Some(s) => Err(Error::malformed(format!(
            "element {:#x} is {s} bytes, expected at most {max}",
            e.id
        ))),
        None => Err(Error::malformed(format!(
            "element {:#x} has unknown size",
            e.id
        ))),
    }
}

pub fn uint(r: &mut Reader, e: &Element) -> Result<u64> {
    let n = need(e, 8)?;
    r.be(n as usize)
}

pub fn sint(r: &mut Reader, e: &Element) -> Result<i64> {
    let n = need(e, 8)? as usize;
    if n == 0 {
        return Ok(0);
    }
    let v = r.be(n)?;
    let shift = 64 - 8 * n as u32;
    Ok(((v << shift) as i64) >> shift)
}

pub fn float(r: &mut Reader, e: &Element) -> Result<f64> {
    match need(e, 8)? {
        0 => Ok(0.0),
        4 => Ok(f32::from_bits(r.be(4)? as u32) as f64),
        8 => Ok(f64::from_bits(r.be(8)?)),
        n => Err(Error::malformed(format!("float of {n} bytes"))),
    }
}

pub fn bytes(r: &mut Reader, e: &Element) -> Result<Vec<u8>> {
    let n = need(e, 64 << 20)?;
    r.read_vec(n as usize)
}

pub fn string(r: &mut Reader, e: &Element) -> Result<String> {
    let mut v = bytes(r, e)?;
    while v.last() == Some(&0) {
        v.pop();
    }
    Ok(String::from_utf8_lossy(&v).into_owned())
}

/// Reads the children of `parent`, calling `f` with each child's header. `f` must either
/// consume the payload or leave the cursor where it was; skipping is done here.
pub fn children(
    r: &mut Reader,
    parent: &Element,
    mut f: impl FnMut(&mut Reader, &Element) -> Result<()>,
) -> Result<()> {
    let end = parent
        .end()
        .ok_or_else(|| Error::malformed(format!("master {:#x} of unknown size", parent.id)))?;
    r.seek(parent.data);
    while r.pos() < end {
        let e = header(r)?;
        let start = r.pos();
        f(r, &e)?;
        let next = match e.end() {
            Some(x) => x,
            None => {
                return Err(Error::malformed(format!(
                    "child {:#x} of unknown size",
                    e.id
                )))
            }
        };
        if r.pos() != next {
            if r.pos() < start || r.pos() > next {
                // The callback over-read: the element lied about its size.
                return Err(Error::malformed(format!(
                    "element {:#x} overran its size",
                    e.id
                )));
            }
            r.seek(next);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vints() {
        assert_eq!(vint(&[0x81]), Some((1, 1)));
        assert_eq!(vint(&[0x40, 0x02]), Some((2, 2)));
        assert_eq!(vint(&[0x10, 0, 0, 5]), Some((5, 4)));
        assert_eq!(svint(&[0xBF]), Some((0, 1)));
        assert_eq!(svint(&[0x80]), Some((-63, 1)));
        assert_eq!(vint(&[0x00]), None);
    }
}
