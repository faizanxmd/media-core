//! Damaged files must fail cleanly: an error, never a panic, a hang or a huge allocation.
//! Each test clip is damaged in hundreds of seeded ways (flipped bytes, zeroed runs,
//! truncation), then opened, read to the end, and seeked around.

use crate::common;

use common::Rng;
use coreplayer::io::{ByteSource, Source};
use coreplayer::media::{Codec, Kind, Packet, Track};
use coreplayer::{codec, container, subtitle, Error, Result, Us};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Mem(Vec<u8>);

impl ByteSource for Mem {
    fn len(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let Some(rest) = self.0.get(offset as usize..) else {
            return Ok(0);
        };
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

fn damage(clean: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut d = clean.to_vec();
    match rng.below(4) {
        0 => {
            // A few random bytes, anywhere (headers included).
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(d.len());
                d[i] = rng.next() as u8;
            }
        }
        1 => {
            // A byte in the first few KB, where the structure lives.
            let i = rng.below(d.len().min(4096));
            d[i] = rng.next() as u8;
        }
        2 => {
            // A run of zeros or 0xFF (a sizes field gone wrong).
            let i = rng.below(d.len());
            let n = (1 + rng.below(64)).min(d.len() - i);
            let v = if rng.below(2) == 0 { 0 } else { 0xFF };
            d[i..i + n].fill(v);
        }
        _ => d.truncate(rng.below(d.len())),
    }
    d
}

/// Opens, reads everything and seeks around; any error is fine, a panic or a hang is not.
fn survive(data: Vec<u8>) {
    let src: Source = Arc::new(Mem(data));
    let Ok(mut d) = container::open(src) else {
        return;
    };
    // Everything after the demuxer that reads the file's bytes: codec setup, the packet
    // filters (length prefixes to start codes), frame headers and subtitle decoders.
    let tracks = d.info().tracks.clone();
    let mut filters: Vec<Vec<Box<dyn codec::Filter>>> = Vec::new();
    let mut subs: Vec<Option<Box<dyn subtitle::Decoder>>> = Vec::new();
    for t in &tracks {
        let cfgs = match t.kind {
            Kind::Audio => codec::audio::options(t).unwrap_or_default(),
            _ => codec::options(t).unwrap_or_default(),
        };
        filters.push(
            cfgs.first()
                .map_or(Vec::new(), |c| codec::build_filters(&c.filters)),
        );
        subs.push(subtitle::decoder(t));
    }
    let start = Instant::now();
    let budget = Duration::from_secs(5);
    let mut read = |d: &mut Box<dyn container::Demuxer>| {
        for _ in 0..20_000 {
            match d.read() {
                Ok(mut p) => {
                    let i = p.track as usize;
                    if let Some(fs) = filters.get_mut(i) {
                        for f in fs.iter_mut() {
                            let _ = f.apply(&mut p);
                        }
                    }
                    let _ = codec::audio::frame_duration(&p.data);
                    if let Some(Some(s)) = subs.get_mut(i) {
                        let _ = s.decode(&p);
                    }
                }
                Err(Error::Eof) | Err(_) => break,
            }
            assert!(start.elapsed() < budget, "reading took too long");
        }
    };
    read(&mut d);
    for to in [0, 7_000_000, 19_000_000, 60_000_000, 3_000_000] {
        if d.seek(Us(to)).is_ok() {
            read(&mut d);
        }
    }
}

fn fuzz(file: &str, seed: u64, rounds: usize) {
    let clean = std::fs::read(file).unwrap();
    let mut rng = Rng(seed);
    for round in 0..rounds {
        let d = damage(&clean, &mut rng);
        let r = std::panic::catch_unwind(|| survive(d));
        assert!(r.is_ok(), "{file}: round {round} (seed {seed}) panicked");
    }
}

#[test]
#[ignore = "slow soak"]
fn damaged_mkv_fails_cleanly() {
    fuzz(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv"),
        0x9E37_79B9_7F4A_7C15,
        300,
    );
}

#[test]
#[ignore = "slow soak"]
fn damaged_mp4_fails_cleanly() {
    fuzz(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mp4"),
        0xD1B5_4A32_D192_ED03,
        300,
    );
}

#[test]
#[ignore = "slow soak"]
fn damaged_fragmented_mp4_fails_cleanly() {
    for (file, seed) in [
        ("frag.mp4", 0x2545_F491_4F6C_DD1D),
        ("frag-sidx.mp4", 0x5851_F42D_4C95_7F2D),
    ] {
        fuzz(
            &format!("{}/tests/data/{file}", env!("CARGO_MANIFEST_DIR")),
            seed,
            300,
        );
    }
}

/// Blu-ray subtitles are pictures run-length coded inside the file: random segments of the
/// right types, with random sizes and contents, must never panic or allocate wildly.
#[test]
#[ignore = "slow soak"]
fn damaged_pgs_fails_cleanly() {
    let mkv = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mkv")).unwrap();
    let d = container::open(Arc::new(Mem(mkv)) as Source).unwrap();
    let mut t: Track = d
        .info()
        .tracks
        .iter()
        .find(|t| t.kind == Kind::Subtitle)
        .unwrap()
        .clone();
    t.codec = Codec::Pgs;
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut pictures = 0;
    for round in 0..2000 {
        let mut dec = subtitle::decoder(&t).unwrap();
        for _ in 0..1 + rng.below(6) {
            let mut data = if rng.below(2) == 0 {
                display_set(&mut rng)
            } else {
                Vec::new()
            };
            for _ in 0..rng.below(5) {
                let kind = [0x14u8, 0x15, 0x16, 0x17, 0x80, rng.next() as u8][rng.below(6)];
                let len = rng.below(600);
                data.push(kind);
                data.extend_from_slice(&(len as u16).to_be_bytes());
                for _ in 0..len {
                    // Mostly small values: sizes and counts that look plausible.
                    let b = if rng.below(3) == 0 {
                        rng.next() as u8
                    } else {
                        rng.below(4) as u8
                    };
                    data.push(b);
                }
            }
            let p = Packet {
                track: t.id,
                pts: Us(rng.below(10_000_000) as i64),
                dts: None,
                duration: None,
                key: true,
                data,
                pos: 0,
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dec.decode(&p)));
            let Ok(items) = r else {
                panic!("pgs round {round} panicked");
            };
            pictures += items
                .iter()
                .filter(|i| matches!(i, subtitle::Item::Cue(_)))
                .count();
        }
    }
    // Some of them decoded all the way to a picture.
    assert!(pictures > 50, "only {pictures} pictures decoded");
}

/// A display set that parses: composition, palette, picture, end; with random sizes,
/// positions and runs.
fn display_set(rng: &mut Rng) -> Vec<u8> {
    let mut out = Vec::new();
    let mut seg = |kind: u8, body: Vec<u8>| {
        out.push(kind);
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(&body);
    };
    let dim =
        |rng: &mut Rng| -> u16 { [0, 1, 7, 64, 1920, 4096, 5000, rng.next() as u16][rng.below(8)] };
    let mut pcs = vec![7, 128, 4, 56, 0x10, 0, 0, 0x80, 0, 0, 1, 0, 0, 0];
    pcs.push(if rng.below(2) == 0 { 0x80 } else { 0 });
    for _ in 0..4 {
        pcs.extend_from_slice(&dim(rng).to_be_bytes());
    }
    seg(0x16, pcs);
    let mut pds = vec![0, 0];
    for i in 0..rng.below(256) {
        pds.extend_from_slice(&[i as u8, rng.next() as u8, 128, 128, 255]);
    }
    seg(0x14, pds);
    let (w, h) = (dim(rng), dim(rng));
    let rle: Vec<u8> = (0..rng.below(4000)).map(|_| rng.next() as u8).collect();
    let mut ods = vec![0, 0, 0, 0xC0];
    let len = rle.len() + 4;
    ods.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
    ods.extend_from_slice(&w.to_be_bytes());
    ods.extend_from_slice(&h.to_be_bytes());
    ods.extend_from_slice(&rle);
    seg(0x15, ods);
    seg(0x80, Vec::new());
    out
}

/// A box whose 64-bit size wraps the offset round to the start of the file must end the scan,
/// not loop over the file forever (or overflow).
#[test]
#[ignore = "slow soak"]
fn mp4_box_size_that_wraps_ends() {
    let clean = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/clip.mp4")).unwrap();
    let ftyp = u32::from_be_bytes(clean[..4].try_into().unwrap()) as usize;
    let mut d = clean[..ftyp].to_vec();
    d.extend_from_slice(&1u32.to_be_bytes());
    d.extend_from_slice(b"free");
    d.extend_from_slice(&(0u64.wrapping_sub(ftyp as u64)).to_be_bytes());
    d.extend_from_slice(&clean[ftyp..]);
    let t = Instant::now();
    let _ = container::open(Arc::new(Mem(d)) as Source);
    assert!(t.elapsed() < Duration::from_secs(2));
}
