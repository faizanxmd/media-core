//! H.264 and HEVC streams are cut into units ("NAL units"). Files put each unit's length in
//! front of it; hardware decoders want a start code there instead. This reads the setup records
//! files store (avcC, hvcC), takes packets apart into units, and turns lengths into start codes.

use crate::error::{Error, Result};

const START: [u8; 4] = [0, 0, 0, 1];

/// Parameter sets from an avcC record, plus the NAL length size.
pub struct Avc {
    pub length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub profile: u8,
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
    })
}

/// Parameter sets from an hvcC record.
pub struct Hvc {
    pub length_size: usize,
    /// VPS, SPS, PPS (and any prefix SEI) in record order.
    pub nals: Vec<Vec<u8>>,
    pub profile: u8,
    pub bit_depth: u8,
    /// Temporal layers; 0 when it doesn't say.
    pub layers: u8,
}

pub fn parse_hvcc(b: &[u8]) -> Result<Hvc> {
    let bad = || Error::malformed("bad hvcC");
    if b.len() < 23 {
        return Err(bad());
    }
    let profile = b[1] & 0x1F;
    // Byte 17: five ones, then the depth over 8. Without the ones it isn't set, and the
    // profile tells (2 is Main 10).
    let bit_depth = match b[17] & 7 {
        0 if b[17] < 0xF8 && profile == 2 => 10,
        over => 8 + over,
    };
    let layers = if b[0] == 1 { (b[21] >> 3) & 7 } else { 0 };
    let length_size = (b[21] & 3) as usize + 1;
    let arrays = b[22] as usize;
    let mut p = 23;
    let mut nals = Vec::new();
    for _ in 0..arrays {
        // Its kind, then how many.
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
        bit_depth,
        layers,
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
///
/// The lengths are checked before a byte changes. When they don't hold and the packet already
/// starts with a start code (an Annex B stream muxed into Matroska as it was), it is left as
/// it is rather than cut apart by lengths it never had.
pub fn to_annexb(data: &mut Vec<u8>, length_size: usize) -> Result<()> {
    if !lengths_hold(data, length_size) {
        if starts_with_start_code(data) {
            return Ok(());
        }
        return Err(Error::malformed("NAL length runs past the packet"));
    }
    if length_size == 4 {
        let mut p = 0;
        while p + 4 <= data.len() {
            let n = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as usize;
            data[p..p + 4].copy_from_slice(&START);
            // `lengths_hold` checked every step stays inside the packet.
            p += 4 + n;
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
        out.extend_from_slice(&START);
        out.extend_from_slice(&data[p..p + n]);
        p += n;
    }
    *data = out;
    Ok(())
}

/// True when `length_size`-byte lengths walk the packet without running past its end (a short
/// tail too small for another length is tolerated, as decoders ignore it).
fn lengths_hold(data: &[u8], length_size: usize) -> bool {
    if !(1..=4).contains(&length_size) {
        return false;
    }
    let mut p = 0usize;
    while p + length_size <= data.len() {
        let n = data[p..p + length_size]
            .iter()
            .fold(0usize, |n, &b| (n << 8) | b as usize);
        // Checked: a corrupt length near u32::MAX would wrap `p` on 32-bit and loop forever.
        match p
            .checked_add(length_size)
            .and_then(|x| x.checked_add(n))
            .filter(|&e| e <= data.len())
        {
            Some(e) => p = e,
            None => return false,
        }
    }
    true
}

/// The type of the HEVC NAL unit that starts with this byte.
pub fn hevc_type(head: u8) -> u8 {
    (head >> 1) & 0x3F
}

/// The packet begins with an Annex B start code (`00 00 01` or `00 00 00 01`).
pub fn starts_with_start_code(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&START)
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
        // Nothing was rewritten on the way to the error.
        let mut d = vec![0, 0, 0, 2, 0x40, 1, 0, 0, 0, 9, 0x42];
        let before = d.clone();
        assert!(to_annexb(&mut d, 4).is_err());
        assert_eq!(d, before);
    }

    #[test]
    fn annexb_packets_in_matroska_pass_as_they_are() {
        // An Annex B stream muxed as it was: VPS, then a slice, with start codes of both sizes.
        // Read as 4-byte lengths, `00 00 00 01` says one byte, then `40 01 0c 01` runs far past.
        let au = vec![
            0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01, 0xff, 0, 0, 1, 0x26, 0x01, 0xaf, 0x10,
        ];
        let mut d = au.clone();
        to_annexb(&mut d, 4).unwrap();
        assert_eq!(d, au);
        let mut d = au.clone();
        to_annexb(&mut d, 2).unwrap();
        assert_eq!(d, au);
        // A three-byte start code first, too.
        let au3 = au[1..].to_vec();
        let mut d = au3.clone();
        to_annexb(&mut d, 4).unwrap();
        assert_eq!(d, au3);
        // Real lengths still win when they hold, even if the first length looks like a start code
        // (`00 00 01 00` = a 256-byte unit).
        let mut lp = vec![0, 0, 1, 0];
        lp.extend(std::iter::repeat_n(0x42u8, 256));
        let mut d = lp.clone();
        to_annexb(&mut d, 4).unwrap();
        assert_eq!(&d[..4], &START);
        assert_eq!(d.len(), lp.len());
    }

    #[test]
    fn an_hvcc_says_its_bit_depth() {
        let depth = |profile, byte| {
            let mut b = [0; 23];
            (b[1], b[17]) = (profile, byte);
            parse_hvcc(&b).unwrap().bit_depth
        };
        assert_eq!(depth(2, 0xFA), 10);
        assert_eq!(depth(1, 0xF8), 8);
        assert_eq!(depth(4, 0xFC), 12);
        // Not set: Main 10 is 10-bit.
        assert_eq!(depth(2, 0), 10);
        assert_eq!(depth(1, 0), 8);
    }
}
