//! Where every sample of a track is and when it plays: the sample tables of a normal MP4
//! (stts, ctts, stsc, stsz, stco, stss) and the runs of a fragmented one (tfhd, tfdt, trun),
//! both turned into the same flat list.

use super::boxes::{children, Bx, Cur};
use crate::error::{Error, Result};
use crate::time::Us;

/// One sample (frame), in the track's own timescale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Decode time.
    pub dts: i64,
    /// Presentation time minus decode time (B-frames make it non-zero).
    pub cts: i32,
    pub dur: u32,
    pub key: bool,
}

impl Sample {
    pub fn pts(&self) -> i64 {
        self.dts + self.cts as i64
    }
}

/// Defaults a fragmented file sets once per track (trex).
#[derive(Clone, Copy, Debug, Default)]
pub struct Defaults {
    pub duration: u32,
    pub size: u32,
    pub flags: u32,
}

/// A sample's flags say "not a sync sample" in bit 16.
fn sync(flags: u32) -> bool {
    flags & 0x0001_0000 == 0
}

/// More samples than any real track has (15 hours of 48 kHz AAC is 2.5 million). A bigger
/// count is a corrupt file, and would not fit in a 32-bit TV's memory anyway.
const MAX_SAMPLES: usize = 4_000_000;

fn count(c: &mut Cur) -> Result<usize> {
    let n = c.u32()? as usize;
    if n > MAX_SAMPLES {
        return Err(Error::malformed("mp4 sample count too large"));
    }
    Ok(n)
}

/// Decode times, run by run (stts), handed out sample by sample or many at once.
struct Durations {
    runs: Vec<(u64, u32)>,
    run: usize,
    /// Samples used of the current run.
    used: u64,
}

impl Durations {
    fn new(stbl: &Bx) -> Result<Durations> {
        let mut runs = Vec::new();
        if let Some(mut c) = table(stbl, b"stts")? {
            runs = entries(&mut c, |c| Ok((c.u32()? as u64, c.u32()?)))?;
        }
        Ok(Durations {
            runs,
            run: 0,
            used: 0,
        })
    }

    /// The total length of the next `n` samples; past the table, each lasts as the last did.
    fn take(&mut self, mut n: u64) -> u64 {
        let mut total = 0u64;
        while n > 0 {
            let Some(&(count, d)) = self.runs.get(self.run) else {
                let last = self.runs.last().map_or(0, |r| r.1);
                return total.saturating_add(n.saturating_mul(last as u64));
            };
            let k = (count - self.used).min(n);
            total = total.saturating_add(k.saturating_mul(d as u64));
            n -= k;
            self.used += k;
            if self.used >= count {
                self.run += 1;
                self.used = 0;
            }
        }
        total
    }
}

/// Uncompressed sound is cut into packets of about this many bytes: its tables list every
/// sample (a frame of a few bytes), millions of them, but a chunk is what is read.
const PCM_PACKET: u64 = 64 << 10;

/// A table of `stbl`, past its version and flags.
fn table<'a>(stbl: &Bx<'a>, kind: &[u8; 4]) -> Result<Option<Cur<'a>>> {
    match stbl.child(kind) {
        Some(b) => Ok(Some(b.full()?.2)),
        None => Ok(None),
    }
}

/// Reads a table's length, then each of its entries.
fn entries<T>(c: &mut Cur, read: impl Fn(&mut Cur) -> Result<T>) -> Result<Vec<T>> {
    let n = c.u32()?;
    (0..n).map(|_| read(c)).collect()
}

fn missing(table: &str) -> Error {
    Error::malformed(format!("mp4 track without {table}"))
}

/// How big a track's samples are.
enum Sizes {
    /// This many, all of one size.
    Same(u64, u32),
    Each(Vec<u32>),
}

impl Sizes {
    fn read(stbl: &Bx) -> Result<Sizes> {
        if let Some(mut c) = table(stbl, b"stsz")? {
            let size = c.u32()?;
            if size != 0 {
                return Ok(Sizes::Same(c.u32()? as u64, size));
            }
            let n = count(&mut c)?;
            return Ok(Sizes::Each((0..n).map(|_| c.u32()).collect::<Result<_>>()?));
        }
        let mut c = table(stbl, b"stz2")?.ok_or_else(|| missing("stsz"))?;
        c.skip(3)?;
        let bits = c.u8()?;
        let n = count(&mut c)?;
        let mut sizes = Vec::with_capacity(n);
        while sizes.len() < n {
            match bits {
                // Two to a byte.
                4 => {
                    let b = c.u8()? as u32;
                    sizes.extend([b >> 4, b & 0x0F]);
                }
                8 => sizes.push(c.u8()? as u32),
                16 => sizes.push(c.u16()? as u32),
                _ => return Err(Error::malformed("mp4 stz2 field size")),
            }
        }
        sizes.truncate(n);
        Ok(Sizes::Each(sizes))
    }
}

/// Each chunk's place in the file, and how many samples it holds.
fn chunks(stbl: &Bx) -> Result<Vec<(u64, u64)>> {
    let offsets = if let Some(mut c) = table(stbl, b"stco")? {
        entries(&mut c, |c| Ok(c.u32()? as u64))?
    } else if let Some(mut c) = table(stbl, b"co64")? {
        entries(&mut c, |c| c.u64())?
    } else {
        return Err(missing("stco"));
    };
    // Runs of chunks with as many samples: (the first one's number, from 1; samples).
    let mut c = table(stbl, b"stsc")?.ok_or_else(|| missing("stsc"))?;
    let runs = entries(&mut c, |c| {
        let run = (c.u32()?, c.u32()? as u64);
        c.u32()?; // sample description index
        Ok(run)
    })?;
    let samples_in = |number: u32| match runs.partition_point(|&(first, _)| first <= number) {
        0 => 0,
        run => runs[run - 1].1,
    };
    Ok((1..)
        .zip(offsets)
        .map(|(number, offset)| (offset, samples_in(number)))
        .collect())
}

/// Uncompressed sound as packets of many frames, `frame` bytes each.
fn pcm_packets(
    chunks: &[(u64, u64)],
    mut left: u64,
    frame: u64,
    mut durs: Durations,
) -> Result<Vec<Sample>> {
    let most = (PCM_PACKET / frame).max(1);
    let mut out = Vec::new();
    let mut dts = 0i64;
    for &(mut offset, frames) in chunks {
        let mut in_chunk = frames.min(left);
        left -= in_chunk;
        while in_chunk > 0 {
            let k = in_chunk.min(most);
            let dur = durs.take(k);
            out.push(Sample {
                offset,
                size: (k * frame) as u32,
                dts,
                cts: 0,
                dur: dur.min(u32::MAX as u64) as u32,
                key: true,
            });
            if out.len() > MAX_SAMPLES {
                return Err(Error::malformed("mp4 sample count too large"));
            }
            offset = offset.saturating_add(k * frame);
            dts = dts.saturating_add(dur as i64);
            in_chunk -= k;
        }
    }
    Ok(out)
}

/// The sample list of a normal (non-fragmented) track's stbl. For uncompressed sound,
/// `pcm_frame` is the size of one frame (a sample for every channel), and the list holds
/// packets of many frames instead.
pub fn from_stbl(stbl: Bx, pcm_frame: Option<u32>) -> Result<Vec<Sample>> {
    let sizes = Sizes::read(&stbl)?;
    let chunks = chunks(&stbl)?;
    let mut durs = Durations::new(&stbl)?;
    let sizes = match (sizes, pcm_frame) {
        (Sizes::Same(n, size), Some(frame)) => {
            // Old QuickTime files give a size of 1 for every sample whatever its real size.
            let frame = if size > 1 { size } else { frame }.max(1);
            return pcm_packets(&chunks, n, frame as u64, durs);
        }
        (Sizes::Same(n, _), None) if n > MAX_SAMPLES as u64 => {
            return Err(Error::malformed("mp4 sample count too large"));
        }
        (Sizes::Same(n, size), None) => vec![size; n as usize],
        (Sizes::Each(sizes), _) => sizes,
    };
    let n = sizes.len();

    // Composition offsets (signed in practice whatever the version says).
    let mut cts = Vec::with_capacity(n);
    if let Some(mut c) = table(&stbl, b"ctts")? {
        for _ in 0..c.u32()? {
            let count = c.u32()? as usize;
            let off = c.u32()? as i32;
            cts.resize((cts.len().saturating_add(count)).min(n), off);
        }
    }
    cts.resize(n, 0);

    // Sync samples, by number from 1; without the table every sample is one.
    let keys = match table(&stbl, b"stss")? {
        Some(mut c) => {
            let mut keys = vec![false; n];
            for number in entries(&mut c, |c| c.u32())? {
                if let Some(k) = keys.get_mut((number as usize).wrapping_sub(1)) {
                    *k = true;
                }
            }
            keys
        }
        None => vec![true; n],
    };

    let mut out = Vec::with_capacity(n);
    let mut dts = 0i64;
    for (mut offset, in_chunk) in chunks {
        for _ in 0..in_chunk.min((n - out.len()) as u64) {
            let i = out.len();
            let dur = durs.take(1).min(u32::MAX as u64) as u32;
            out.push(Sample {
                offset,
                size: sizes[i],
                dts,
                cts: cts[i],
                dur,
                key: keys[i],
            });
            offset = offset.saturating_add(sizes[i] as u64);
            dts = dts.saturating_add(dur as i64);
        }
    }
    Ok(out)
}

/// What one traf adds: its track and samples. `moof` is the moof box's file offset, which
/// data offsets count from unless the traf says otherwise. `next_dts` is when a track goes on,
/// for a traf that doesn't say.
pub fn from_traf(
    traf: Bx,
    moof: u64,
    defaults: impl Fn(u32) -> Defaults,
    next_dts: impl Fn(u32) -> i64,
) -> Result<(u32, Vec<Sample>)> {
    let tfhd = traf
        .child(b"tfhd")
        .ok_or_else(|| Error::malformed("mp4 traf without tfhd"))?;
    let (_, f, mut c) = tfhd.full()?;
    let track = c.u32()?;
    let d = defaults(track);
    let base = if f & 0x01 != 0 { c.u64()? } else { moof };
    if f & 0x02 != 0 {
        c.u32()?; // sample description index
    }
    let def_dur = if f & 0x08 != 0 { c.u32()? } else { d.duration };
    let def_size = if f & 0x10 != 0 { c.u32()? } else { d.size };
    let def_flags = if f & 0x20 != 0 { c.u32()? } else { d.flags };

    let mut dts = match traf.child(b"tfdt") {
        Some(b) => {
            let (v, _, mut c) = b.full()?;
            c.uv(v)? as i64
        }
        None => next_dts(track),
    };
    let mut out = Vec::new();
    // Runs without a data offset follow the previous one.
    let mut data = base;
    for run in children(traf.body).filter(|b| b.is(b"trun")) {
        let (_, rf, mut c) = run.full()?;
        let count = c.u32()?;
        if count as usize > MAX_SAMPLES {
            return Err(Error::malformed("mp4 run too long"));
        }
        if rf & 0x01 != 0 {
            data = (base as i64 + c.u32()? as i32 as i64) as u64;
        }
        let first_flags = if rf & 0x04 != 0 { Some(c.u32()?) } else { None };
        for i in 0..count {
            let dur = if rf & 0x100 != 0 { c.u32()? } else { def_dur };
            let size = if rf & 0x200 != 0 { c.u32()? } else { def_size };
            let flags = if rf & 0x400 != 0 {
                c.u32()?
            } else if i == 0 {
                first_flags.unwrap_or(def_flags)
            } else {
                def_flags
            };
            let cts = if rf & 0x800 != 0 { c.u32()? as i32 } else { 0 };
            out.push(Sample {
                offset: data,
                size,
                dts,
                cts,
                dur,
                key: sync(flags),
            });
            data += size as u64;
            dts += dur as i64;
        }
    }
    Ok((track, out))
}

/// Where a track's fragments start, by time, from a segment index (sidx) that ends at `end`
/// (offsets count from there). None when it is another track's, or points at more indexes
/// rather than at fragments, or its fragments don't each start on a keyframe.
pub fn sidx(b: Bx, track: u32, end: u64) -> Result<Option<Vec<(Us, u64)>>> {
    let (v, _, mut c) = b.full()?;
    if c.u32()? != track {
        return Ok(None);
    }
    let ts = c.u32()?;
    let mut t = c.uv(v)?;
    let first = c.uv(v)?;
    c.skip(2)?;
    let n = c.u16()?;
    if ts == 0 {
        return Ok(None);
    }
    let bad = || Error::malformed("mp4 sidx points past the end");
    let mut at = end.checked_add(first).ok_or_else(bad)?;
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let size = c.u32()?;
        let dur = c.u32()?;
        let sap = c.u32()?;
        if size >> 31 != 0 || sap >> 31 == 0 {
            return Ok(None);
        }
        let ticks = i64::try_from(t).unwrap_or(i64::MAX);
        out.push((Us::from_ticks(ticks, 1, ts as u64), at));
        at = at
            .checked_add((size & 0x7FFF_FFFF) as u64)
            .ok_or_else(bad)?;
        t = t.saturating_add(dur as u64);
    }
    Ok(Some(out))
}

/// Where a track's keyframes are, by time, from the fragment index at the end of the file
/// (tfra boxes in mfra): their times (in the track's `timescale`) and moof offsets.
pub fn tfra(mfra: Bx, track: u32, timescale: u32) -> Result<Vec<(Us, u64)>> {
    for b in children(mfra.body).filter(|b| b.is(b"tfra")) {
        let (v, _, mut c) = b.full()?;
        if c.u32()? != track {
            continue;
        }
        let sizes = c.u32()?;
        // Each entry ends with traf, trun and sample numbers of 1 to 4 bytes each.
        let numbers = ((sizes >> 4 & 3) + (sizes >> 2 & 3) + (sizes & 3) + 3) as usize;
        let n = count(&mut c)?;
        let mut out = Vec::with_capacity(n.min(c.left() / 8 + 1));
        for _ in 0..n {
            let t = i64::try_from(c.uv(v)?).unwrap_or(i64::MAX);
            let moof = c.uv(v)?;
            c.skip(numbers)?;
            out.push((Us::from_ticks(t, 1, timescale.max(1) as u64), moof));
        }
        return Ok(out);
    }
    Ok(Vec::new())
}

/// Reads trex defaults out of mvex.
pub fn trex(mvex: Bx) -> Vec<(u32, Defaults)> {
    children(mvex.body)
        .filter(|b| b.is(b"trex"))
        .filter_map(|b| {
            let (_, _, mut c): (u8, u32, Cur) = b.full().ok()?;
            let track = c.u32().ok()?;
            c.u32().ok()?; // description index
            Some((
                track,
                Defaults {
                    duration: c.u32().ok()?,
                    size: c.u32().ok()?,
                    flags: c.u32().ok()?,
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::boxes::mk;
    use super::*;

    fn full(kind: &[u8; 4], words: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        for w in words {
            b.extend_from_slice(&w.to_be_bytes());
        }
        mk(kind, &b)
    }

    #[test]
    fn stbl_with_chunks_bframes_and_keys() {
        // 5 samples in chunks of 3 and 2; sizes 10..14; 1000 ticks each; sample 1 and 4 sync.
        let stbl = mk(
            b"stbl",
            &[
                full(b"stsz", &[0, 5, 10, 11, 12, 13, 14]),
                full(b"stco", &[2, 100, 500]),
                full(b"stsc", &[2, 1, 3, 1, 2, 2, 1]),
                full(b"stts", &[1, 5, 1000]),
                full(b"ctts", &[2, 1, 2000, 4, 0]),
                full(b"stss", &[2, 1, 4]),
            ]
            .concat(),
        );
        let b = children(&stbl).next().unwrap();
        let s = from_stbl(b, None).unwrap();
        let got: Vec<_> = s
            .iter()
            .map(|x| (x.offset, x.size, x.dts, x.pts(), x.key))
            .collect();
        assert_eq!(
            got,
            vec![
                (100, 10, 0, 2000, true),
                (110, 11, 1000, 1000, false),
                (121, 12, 2000, 2000, false),
                (500, 13, 3000, 3000, true),
                (513, 14, 4000, 4000, false),
            ]
        );
    }

    #[test]
    fn uncompressed_sound_comes_in_packets_however_many_samples() {
        // 10 million 4-byte frames (3.5 minutes at 48 kHz) in 100 chunks: far more samples
        // than a table may list one by one. Old QuickTime files say size 1 for each.
        for fixed in [4u32, 1] {
            let offsets: Vec<u32> = (0..100).map(|i| 1000 + i * 400_000).collect();
            let stbl = mk(
                b"stbl",
                &[
                    full(b"stsz", &[fixed, 10_000_000]),
                    full(b"stco", &[&[100], &offsets[..]].concat()),
                    full(b"stsc", &[1, 1, 100_000, 1]),
                    full(b"stts", &[1, 10_000_000, 1]),
                ]
                .concat(),
            );
            let b = children(&stbl).next().unwrap();
            let s = from_stbl(b, Some(4)).unwrap();
            // 64 KB packets: 16384 frames, so 7 to a chunk of 100 000.
            assert_eq!(s.len(), 700);
            assert_eq!(s.iter().map(|x| x.size as u64).sum::<u64>(), 40_000_000);
            assert_eq!(
                (s[1].offset, s[1].dts, s[1].dur),
                (1000 + 65536, 16384, 16384)
            );
            let last = s.last().unwrap();
            assert_eq!((last.dts, last.dur), (10_000_000 - 1696, 1696));
            assert!(s.iter().all(|x| x.key));
        }
    }

    #[test]
    fn traf_runs() {
        // tfhd: track 1, default-base-is-moof, default duration 512, default flags "not sync".
        let mut tfhd = vec![0, 0x02, 0, 0x28];
        for w in [1u32, 512, 0x0001_0000] {
            tfhd.extend_from_slice(&w.to_be_bytes());
        }
        let mut tfdt = vec![1, 0, 0, 0];
        tfdt.extend_from_slice(&90_000u64.to_be_bytes());
        // trun: 2 samples, data offset 200, first sample flags "sync", then each size.
        let mut trun = vec![0, 0, 0x02, 0x05];
        for w in [2u32, 200, 0x0200_0000, 300, 40] {
            trun.extend_from_slice(&w.to_be_bytes());
        }
        let traf = mk(
            b"traf",
            &[mk(b"tfhd", &tfhd), mk(b"tfdt", &tfdt), mk(b"trun", &trun)].concat(),
        );
        let b = children(&traf).next().unwrap();
        let (t, s) = from_traf(b, 1000, |_| Defaults::default(), |_| 0).unwrap();
        assert_eq!(t, 1);
        let got: Vec<_> = s.iter().map(|x| (x.offset, x.size, x.dts, x.key)).collect();
        assert_eq!(
            got,
            vec![(1200, 300, 90_000, true), (1500, 40, 90_512, false)]
        );
    }
}
