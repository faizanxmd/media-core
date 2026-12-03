//! H.264 and HEVC bitstreams: the setup records containers store (avcC, hvcC), and turning
//! length-prefixed NAL units into the start-code form hardware decoders want.

use crate::error::{Error, Result};

const START: [u8; 4] = [0, 0, 0, 1];

/// Parameter sets from an avcC record, plus the NAL length size.
pub struct Avc {
    pub length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub profile: u8,
    pub level: u8,
}

pub fn parse_avcc(b: &[u8]) -> Result<Avc> {
    let bad = || Error::malformed("bad avcC");
    if b.len() < 7 || b[0] != 1 {
        return Err(bad());
    }
    let length_size = (b[4] & 3) as usize + 1;
    let mut p = 5;
    let list = |count: usize, p: &mut usize| -> Result<Vec<Vec<u8>>> {
        let mut v = Vec::new();
        for _ in 0..count {
            let n =
                u16::from_be_bytes([*b.get(*p).ok_or_else(bad)?, *b.get(*p + 1).ok_or_else(bad)?])
                    as usize;
            *p += 2;
            v.push(b.get(*p..*p + n).ok_or_else(bad)?.to_vec());
            *p += n;
        }
        Ok(v)
    };
    let nsps = (b[p] & 0x1F) as usize;
    p += 1;
    let sps = list(nsps, &mut p)?;
    let npps = *b.get(p).ok_or_else(bad)? as usize;
    p += 1;
    let pps = list(npps, &mut p)?;
    Ok(Avc {
        length_size,
        sps,
        pps,
        profile: b[1],
        level: b[3],
    })
}

/// Parameter sets from an hvcC record.
pub struct Hvc {
    pub length_size: usize,
    /// VPS, SPS, PPS (and any prefix SEI) in record order.
    pub nals: Vec<Vec<u8>>,
    pub profile: u8,
    pub tier: bool,
    pub level: u8,
}

pub fn parse_hvcc(b: &[u8]) -> Result<Hvc> {
    let bad = || Error::malformed("bad hvcC");
    if b.len() < 23 {
        return Err(bad());
    }
    let profile = b[1] & 0x1F;
    let tier = b[1] & 0x20 != 0;
    let level = b[12];
    let length_size = (b[21] & 3) as usize + 1;
    let arrays = b[22] as usize;
    let mut p = 23;
    let mut nals = Vec::new();
    for _ in 0..arrays {
        let _kind = *b.get(p).ok_or_else(bad)? & 0x3F;
        let count = u16::from_be_bytes([
            *b.get(p + 1).ok_or_else(bad)?,
            *b.get(p + 2).ok_or_else(bad)?,
        ]) as usize;
        p += 3;
        for _ in 0..count {
            let n = u16::from_be_bytes([*b.get(p).ok_or_else(bad)?, *b.get(p + 1).ok_or_else(bad)?])
                as usize;
            p += 2;
            nals.push(b.get(p..p + n).ok_or_else(bad)?.to_vec());
            p += n;
        }
    }
    Ok(Hvc {
        length_size,
        nals,
        profile,
        tier,
        level,
    })
}

/// NAL units joined with start codes, as MediaCodec's csd buffers take them.
pub fn annexb(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::with_capacity(nals.iter().map(|n| n.len() + 4).sum());
    for n in nals {
        v.extend_from_slice(&START);
        v.extend_from_slice(n);
    }
    v
}

/// Rewrites a length-prefixed access unit to start codes. With 4-byte lengths (nearly every
/// file) this is done in place without moving a byte of picture data.
pub fn to_annexb(data: &mut Vec<u8>, length_size: usize) -> Result<()> {
    let bad = || Error::malformed("NAL length runs past the packet");
    if length_size == 4 {
        let mut p = 0;
        while p + 4 <= data.len() {
            let n = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as usize;
            data[p..p + 4].copy_from_slice(&START);
            // Checked: a corrupt length near u32::MAX would wrap `p` on 32-bit and loop forever.
            p = p
                .checked_add(4)
                .and_then(|x| x.checked_add(n))
                .filter(|&e| e <= data.len())
                .ok_or_else(bad)?;
        }
        return Ok(());
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut p = 0;
    while p + length_size <= data.len() {
        let mut n = 0usize;
        for i in 0..length_size {
            n = (n << 8) | data[p + i] as usize;
        }
        p += length_size;
        let nal = data.get(p..p + n).ok_or_else(bad)?;
        out.extend_from_slice(&START);
        out.extend_from_slice(nal);
        p += n;
    }
    *data = out;
    Ok(())
}

/// The NAL units of a length-prefixed access unit as (header offset, end), or None when the
/// lengths don't cover the packet exactly (it is something else, start codes perhaps).
pub fn split_length_prefixed(data: &[u8], length_size: usize) -> Option<Vec<(usize, usize)>> {
    if !(1..=4).contains(&length_size) {
        return None;
    }
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        let head = data.get(p..p.checked_add(length_size)?)?;
        let n = head.iter().fold(0usize, |n, &b| (n << 8) | b as usize);
        let s = p + length_size;
        let e = s.checked_add(n).filter(|&e| e <= data.len())?;
        if n == 0 {
            return None;
        }
        out.push((s, e));
        p = e;
    }
    (!out.is_empty()).then_some(out)
}

/// Iterates NAL units of a start-code access unit as (header byte offset, payload).
pub fn split_annexb(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = None;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut end = i;
                while end > s && data[end - 1] == 0 {
                    end -= 1;
                }
                out.push((s, end));
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        out.push((s, data.len()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_prefix_to_start_codes() {
        let mut d = vec![0, 0, 0, 2, 0x40, 1, 0, 0, 0, 1, 0x42];
        to_annexb(&mut d, 4).unwrap();
        assert_eq!(d, vec![0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42]);
        let mut d = vec![0, 2, 0x40, 1, 0, 1, 0x42];
        to_annexb(&mut d, 2).unwrap();
        assert_eq!(d, vec![0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42]);
        assert_eq!(split_annexb(&d), vec![(4, 6), (10, 11)]);
    }

    #[test]
    fn rejects_lying_lengths() {
        let mut d = vec![0, 0, 0, 9, 1];
        assert!(to_annexb(&mut d, 4).is_err());
    }
}
