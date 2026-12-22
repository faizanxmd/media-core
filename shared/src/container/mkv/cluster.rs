//! Reading clusters: blocks, lacing, and recovering from damage.

use super::ebml::{self, header, svint, vint, Element};
use super::ids::{self, *};
use super::Mkv;
use crate::bytes::Reader;
use crate::error::{Error, Result};
use crate::media::{Kind, Packet};
use crate::time::Us;

/// No real block is near this; a bigger size is a corrupt file (and would not fit 32-bit memory).
const MAX_BLOCK: u64 = 64 << 20;
/// How far past damage the next cluster is looked for.
const RESYNC_SPAN: u64 = 64 << 20;

impl Mkv {
    pub(super) fn next_packet(&mut self) -> Result<Packet> {
        loop {
            if let Some(p) = self.pending.pop_front() {
                return Ok(p);
            }
            match self.step() {
                Ok(()) => {}
                Err(Error::Malformed(why)) => self.resync(&why)?,
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads one element at the cursor: enters a cluster, takes a block, or skips.
    fn step(&mut self) -> Result<()> {
        let at = self.r.pos();
        if self.in_cluster {
            if self.cluster_end.is_some_and(|end| at >= end) {
                self.in_cluster = false;
                return Ok(());
            }
            let e = match header(&mut self.r) {
                Ok(e) => e,
                Err(Error::Eof) if self.cluster_end.is_none() => return Err(Error::Eof),
                Err(e) => return Err(e),
            };
            if ids::is_top_level(e.id) {
                // An unknown-size cluster ends where the next top-level element begins.
                self.in_cluster = false;
                self.r.seek(at);
                return Ok(());
            }
            let Some(end) = e.end() else {
                return Err(Error::malformed(format!(
                    "block element {:#x} of unknown size",
                    e.id
                )));
            };
            if self.cluster_end.is_some_and(|ce| end > ce) {
                return Err(Error::malformed("block runs past its cluster"));
            }
            if e.size.is_some_and(|s| s > MAX_BLOCK) {
                // A size no block has: its end can't be trusted either.
                return Err(Error::malformed("Matroska block too large"));
            }
            let read = match e.id {
                CLUSTER_TIMESTAMP => {
                    ebml::uint(&mut self.r, &e).map(|t| self.cluster_ts = t as i64)
                }
                SIMPLE_BLOCK => self.block(&e, None, true),
                BLOCK_GROUP => self.group(&e),
                _ => Ok(()),
            };
            match read {
                // Damage inside an element whose end is known: only it is lost, and the
                // cluster goes on after it (a cluster can hold seconds of film).
                Ok(()) | Err(Error::Malformed(_)) => {}
                Err(e) => return Err(e),
            }
            self.r.seek(end);
            return Ok(());
        }
        if self.segment_end.is_some_and(|end| at >= end) {
            return Err(Error::Eof);
        }
        let e = header(&mut self.r)?;
        if e.id == CLUSTER {
            self.in_cluster = true;
            self.cluster_end = e.end();
            self.cluster_ts = 0;
            return Ok(());
        }
        match e.end() {
            Some(end) => {
                self.r.seek(end);
                Ok(())
            }
            None => Err(Error::malformed(format!(
                "top-level {:#x} of unknown size",
                e.id
            ))),
        }
    }

    fn group(&mut self, g: &Element) -> Result<()> {
        let end = g
            .end()
            .ok_or_else(|| Error::malformed("BlockGroup of unknown size"))?;
        let mut block = None;
        let mut duration = None;
        let mut referenced = false;
        while self.r.pos() < end {
            let e = header(&mut self.r)?;
            let next = e
                .end()
                .ok_or_else(|| Error::malformed("unknown size in BlockGroup"))?;
            match e.id {
                BLOCK => block = Some(e),
                BLOCK_DURATION => duration = Some(ebml::uint(&mut self.r, &e)? as i64),
                REFERENCE_BLOCK => referenced = true,
                _ => {}
            }
            self.r.seek(next);
        }
        if let Some(b) = block {
            self.r.seek(b.data);
            self.block(&b, duration, !referenced)?;
        }
        Ok(())
    }

    /// Parses a (Simple)Block and queues its frames as packets.
    fn block(&mut self, e: &Element, duration_ticks: Option<i64>, key_flag: bool) -> Result<()> {
        let size = e
            .size
            .filter(|&s| s <= MAX_BLOCK)
            .ok_or_else(|| Error::malformed("block of unknown or impossible size"))?;
        let size = size as usize;
        let pos = e.data;
        // Track number vint, 2-byte timestamp, flags.
        let first = self.r.u8()?;
        let tlen = first.leading_zeros() as usize + 1;
        if tlen > 8 || size < tlen + 3 {
            return Err(Error::malformed("bad block header"));
        }
        let mut head = [0u8; 11];
        head[0] = first;
        self.r.read_exact(&mut head[1..tlen + 3])?;
        let (number, _) = vint(&head[..tlen]).ok_or_else(|| Error::malformed("bad block track"))?;
        let Some(track) = self.track_for_number(number) else {
            return Ok(());
        };
        if !self.selected[track as usize] {
            return Ok(()); // the caller skips to the element's end
        }
        let rel = i16::from_be_bytes([head[tlen], head[tlen + 1]]) as i64;
        let flags = head[tlen + 2];
        let simple = e.id == SIMPLE_BLOCK;
        let key = if simple { flags & 0x80 != 0 } else { key_flag };
        let lacing = (flags >> 1) & 3;
        let body = size - tlen - 3;

        let t = &self.info.tracks[track as usize];
        let x = &self.extra[track as usize];
        let is_video = t.kind == Kind::Video;
        let strip = x.strip.clone();
        let zlib = x.zlib;
        let frame_dur = x.default_duration;
        if x.encrypted {
            // Unreadable track: drop its packets, keep the rest of the file playing.
            return Ok(());
        }
        let pts = self.ticks(self.cluster_ts.saturating_add(rel));

        let mut frames: Vec<Vec<u8>> = if lacing == 0 {
            let mut v = Vec::with_capacity(body + strip.as_ref().map_or(0, |s| s.len()));
            if let Some(s) = &strip {
                v.extend_from_slice(s);
            }
            let at = v.len();
            v.resize(at + body, 0);
            self.r.read_exact(&mut v[at..])?;
            vec![v]
        } else {
            let raw = self.r.read_vec(body)?;
            let sizes = lace_sizes(&raw, lacing)?;
            let mut off = 1 + sizes.header;
            let mut out = Vec::with_capacity(sizes.sizes.len());
            for s in sizes.sizes {
                let mut v = strip.clone().unwrap_or_default();
                v.extend_from_slice(&raw[off..off + s]);
                off += s;
                out.push(v);
            }
            out
        };

        if zlib {
            for f in frames.iter_mut() {
                *f = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(f, 16 << 20)
                    .map_err(|_| Error::malformed("bad zlib frame"))?;
            }
        }

        // Frame length: BlockDuration covers the whole block, DefaultDuration one frame.
        let n = frames.len() as i64;
        let per_frame = match duration_ticks {
            Some(d) => Some(Us(self.ticks(d).0 / n.max(1))),
            // Laced frames without a stated length all would share the block's time: read it
            // from the frame (Dolby and DTS headers say).
            None => frame_dur.or_else(|| {
                (n > 1)
                    .then(|| crate::codec::audio::frame_duration(&frames[0]))
                    .flatten()
            }),
        };
        for (i, data) in frames.into_iter().enumerate() {
            let step = per_frame.map_or(Us::ZERO, |d| Us(d.0.saturating_mul(i as i64)));
            self.pending.push_back(Packet {
                track,
                pts: pts + step,
                dts: None,
                duration: per_frame,
                key: if is_video { key } else { true },
                data,
                pos,
            });
        }
        Ok(())
    }

    /// After damage: finds the next cluster and continues there. Damage with no cluster
    /// after it, up to the end of the file, is the end of the film.
    fn resync(&mut self, why: &str) -> Result<()> {
        let from = self.r.pos() + 1;
        match find_cluster(&mut self.r, from, RESYNC_SPAN)? {
            Some(pos) => {
                self.in_cluster = false;
                self.pending.clear();
                self.r.seek(pos);
                Ok(())
            }
            None => {
                let end = match (self.r.len(), self.segment_end) {
                    (Some(l), Some(s)) => Some(l.min(s)),
                    (l, s) => l.or(s),
                };
                if end.is_some_and(|e| from.saturating_add(RESYNC_SPAN) >= e) {
                    Err(Error::Eof)
                } else {
                    Err(Error::malformed(format!("{why}, and no cluster follows")))
                }
            }
        }
    }
}

struct Laces {
    /// Bytes of lace header after the count byte.
    header: usize,
    sizes: Vec<usize>,
}

/// Frame sizes of a laced block body (`raw` starts at the lace count byte).
fn lace_sizes(raw: &[u8], lacing: u8) -> Result<Laces> {
    let bad = || Error::malformed("bad lacing");
    let count = *raw.first().ok_or_else(bad)? as usize + 1;
    let mut sizes = Vec::with_capacity(count);
    let mut p = 1usize;
    match lacing {
        1 => {
            // Xiph: each size is a run of 255s plus a final byte.
            for _ in 0..count - 1 {
                let mut s = 0usize;
                loop {
                    let b = *raw.get(p).ok_or_else(bad)?;
                    p += 1;
                    s = s.checked_add(b as usize).ok_or_else(bad)?;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        2 => {
            let total = raw.len() - 1;
            if !total.is_multiple_of(count) {
                return Err(bad());
            }
            sizes = vec![total / count; count - 1];
        }
        3 => {
            // EBML: the first size, then signed differences.
            let (first, used) = vint(raw.get(p..).ok_or_else(bad)?).ok_or_else(bad)?;
            p += used;
            let mut prev = i64::try_from(first).map_err(|_| bad())?;
            sizes.push(usize::try_from(prev).map_err(|_| bad())?);
            for _ in 1..count - 1 {
                let (d, used) = svint(raw.get(p..).ok_or_else(bad)?).ok_or_else(bad)?;
                p += used;
                prev = prev.checked_add(d).ok_or_else(bad)?;
                sizes.push(usize::try_from(prev).map_err(|_| bad())?);
            }
        }
        _ => return Err(bad()),
    }
    // Damaged sizes may add up past the block (or past usize, on the TV's 32-bit ARM).
    let used = sizes
        .iter()
        .try_fold(p, |a, &s| a.checked_add(s))
        .ok_or_else(bad)?;
    let rest = raw.len().checked_sub(used).ok_or_else(bad)?;
    sizes.push(rest);
    Ok(Laces {
        header: p - 1,
        sizes,
    })
}

/// Scans forward from `from` for a Cluster id that parses as a cluster header, within `limit` bytes.
pub(super) fn find_cluster(r: &mut Reader, from: u64, limit: u64) -> Result<Option<u64>> {
    const ID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
    let mut at = from;
    let end = r.len().map_or(from + limit, |l| l.min(from + limit));
    let mut buf = vec![0u8; 64 * 1024];
    while at < end {
        r.seek(at);
        let n = (buf.len() as u64).min(end - at) as usize;
        let got = match r.read_exact(&mut buf[..n]) {
            Ok(()) => n,
            Err(Error::Eof) => return Ok(None),
            Err(e) => return Err(e),
        };
        if let Some(i) = buf[..got].windows(4).position(|w| w == ID) {
            let pos = at + i as u64;
            r.seek(pos);
            // Plausible if a size follows and a timestamp element comes first.
            if let Ok(e) = header(r) {
                if e.id == CLUSTER {
                    if let Ok(t) = header(r) {
                        if t.id == CLUSTER_TIMESTAMP {
                            return Ok(Some(pos));
                        }
                    }
                }
            }
            at = pos + 1;
            continue;
        }
        at += got.saturating_sub(3).max(1) as u64;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ebml_lacing_with_absurd_sizes_fails() {
        // 3 frames: a first size of 2^56 - 2 (8-byte vint), then a huge positive difference.
        let mut raw = vec![2, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE];
        raw.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE, 0, 0]);
        assert!(lace_sizes(&raw, 3).is_err());
    }

    #[test]
    fn xiph_lacing() {
        // 3 frames: sizes 300 (255+45), 2, and the rest (4).
        let mut raw = vec![2u8, 255, 45, 2];
        raw.extend(vec![0u8; 300 + 2 + 4]);
        let l = lace_sizes(&raw, 1).unwrap();
        assert_eq!(l.sizes, vec![300, 2, 4]);
        assert_eq!(l.header, 3);
    }

    #[test]
    fn ebml_lacing() {
        // 3 frames: 10, 10 + (-2) = 8, rest.
        let mut raw = vec![2u8, 0x8A, 0xBD];
        raw.extend(vec![0u8; 10 + 8 + 5]);
        let l = lace_sizes(&raw, 3).unwrap();
        assert_eq!(l.sizes, vec![10, 8, 5]);
    }

    #[test]
    fn fixed_lacing() {
        let raw = [1u8, 1, 2, 3, 4];
        assert_eq!(lace_sizes(&raw, 2).unwrap().sizes, vec![2, 2]);
    }
}
