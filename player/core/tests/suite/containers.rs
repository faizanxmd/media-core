//! What the demuxers do with real files: every sample read, seeks that land right, and how
//! much of the file a seek has to read.

use crate::common;

use common::*;
use coreplayer::container::{self, Demuxer};
use coreplayer::io::{ByteSource, Source};
use coreplayer::media::Kind;
use coreplayer::{Error, Result, Us};
use std::sync::{Arc, Mutex};

const FRAG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/frag.mp4");
const FRAG_SIDX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/frag-sidx.mp4");

/// A file in memory that notes every read.
struct Mem {
    data: Vec<u8>,
    reads: Mutex<Vec<(u64, usize)>>,
}

impl ByteSource for Mem {
    fn len(&self) -> Option<u64> {
        Some(self.data.len() as u64)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let Some(rest) = self.data.get(offset as usize..) else {
            return Ok(0);
        };
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.reads.lock().unwrap().push((offset, n));
        Ok(n)
    }
}

fn mem(data: Vec<u8>) -> Arc<Mem> {
    Arc::new(Mem {
        data,
        reads: Mutex::default(),
    })
}

fn open(m: &Arc<Mem>) -> Box<dyn Demuxer> {
    let src: Source = m.clone();
    container::open(src).unwrap()
}

/// frag.mp4 without its index at the end (mfra): fragments with nothing to say where they are.
fn bare() -> Vec<u8> {
    let f = std::fs::read(FRAG).unwrap();
    let at = f.windows(4).rposition(|w| w == b"mfra").unwrap() - 4;
    f[..at].to_vec()
}

fn video_times(d: &mut dyn Demuxer) -> Vec<Us> {
    let v = d
        .info()
        .tracks
        .iter()
        .find(|t| t.kind == Kind::Video)
        .unwrap()
        .id;
    let mut out = Vec::new();
    loop {
        match d.read() {
            Ok(p) if p.track == v => out.push(p.pts),
            Ok(_) => {}
            Err(Error::Eof) => return out,
            Err(e) => panic!("{e}"),
        }
    }
}

/// The first video packet after a seek.
fn first_video(d: &mut dyn Demuxer) -> (Us, bool) {
    loop {
        let p = d.read().unwrap();
        if d.info().tracks[p.track as usize].kind == Kind::Video {
            return (p.pts, p.key);
        }
    }
}

fn variants() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("mfra", std::fs::read(FRAG).unwrap()),
        ("sidx", std::fs::read(FRAG_SIDX).unwrap()),
        ("bare", bare()),
    ]
}

#[test]
fn a_fragmented_mp4_reads_like_the_normal_one() {
    let normal = video_times(&mut *open(&mem(std::fs::read(MP4).unwrap())));
    assert_eq!(normal.len(), 480);
    for (name, data) in variants() {
        let got = video_times(&mut *open(&mem(data)));
        assert_eq!(got, normal, "{name}");
    }
}

#[test]
fn seeks_in_a_fragmented_mp4_land_on_the_keyframe_before() {
    for (name, data) in variants() {
        let mut d = open(&mem(data));
        for (to, kf) in [(16_500, 16_005), (3_000, 2_005), (19_900, 18_005), (0, 5)] {
            let landed = d.seek(Us::from_ms(to)).unwrap();
            assert_eq!(landed, Us::from_ms(kf), "{name}: seek to {to} ms");
            assert_eq!(first_video(&mut *d), (Us::from_ms(kf), true), "{name}");
        }
    }
}

#[test]
fn a_seek_in_an_indexed_fragmented_mp4_reads_only_near_the_target() {
    for (name, data) in variants().into_iter().take(2) {
        let m = mem(data);
        let mut d = open(&m);
        m.reads.lock().unwrap().clear();
        d.seek(Us::from_ms(16_500)).unwrap();
        first_video(&mut *d);
        // The fragment at 16 s starts near 210 KB (the one before at 185 KB, kept in reach).
        let reads = m.reads.lock().unwrap().clone();
        assert!(
            reads.iter().all(|&(at, _)| at >= 180_000),
            "{name}: {reads:?}"
        );
    }
}

#[test]
fn an_indexed_fragmented_mp4_lists_its_keyframes() {
    let want: Vec<Us> = (0..10).map(|i| Us::from_ms(5 + 2000 * i)).collect();
    for (name, data) in variants() {
        let d = open(&mem(data));
        let got = d.keyframes().to_vec();
        if name == "bare" {
            // Not known up front: none, rather than only the first few.
            assert!(got.is_empty(), "{got:?}");
        } else {
            assert_eq!(got, want, "{name}");
        }
    }
}

/// Uncompressed sound in MOV, as cameras and editors write it: 1 s of a 440 Hz tone at 1/8
/// of full scale, 8 kHz mono, in each shape. It must come out as that tone, not noise.
#[test]
fn every_kind_of_mov_pcm_comes_out_as_the_tone() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
    for kind in ["sowt", "twos", "s8", "in24le", "fl32le"] {
        let mut d = open(&mem(std::fs::read(format!("{dir}/pcm-{kind}.mov")).unwrap()));
        let track = d.info().tracks[0].clone();
        let cfg = coreplayer::codec::audio::options(&track).unwrap().remove(0);
        let mut filters = coreplayer::codec::build_filters(&cfg.filters);
        let mut pcm: Vec<i16> = Vec::new();
        loop {
            let mut p = match d.read() {
                Ok(p) => p,
                Err(Error::Eof) => break,
                Err(e) => panic!("{kind}: {e}"),
            };
            for f in filters.iter_mut() {
                f.apply(&mut p).unwrap();
            }
            pcm.extend(
                p.data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b)),
            );
        }
        assert_eq!(pcm.len(), 8000, "{kind}");
        let peak = pcm.iter().map(|v| v.unsigned_abs()).max().unwrap();
        assert!((3500..4600).contains(&peak), "{kind}: peak {peak}");
        let crossings = pcm.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        assert!(
            (870..890).contains(&crossings),
            "{kind}: {crossings} crossings"
        );
    }
}

// ---- Matroska ----

/// (id, data start, data size) of the EBML elements in `b[from..to]`.
fn ebml(b: &[u8], from: usize, to: usize) -> Vec<(u32, usize, usize)> {
    let vint = |p: usize| {
        let len = b[p].leading_zeros() as usize + 1;
        (
            len,
            b[p..p + len].iter().fold(0u64, |a, &x| (a << 8) | x as u64),
        )
    };
    let mut out = Vec::new();
    let mut p = from;
    while p < to {
        let (il, id) = vint(p);
        let (sl, raw) = vint(p + il);
        let size = usize::try_from(raw & ((1u64 << (7 * sl)) - 1)).unwrap();
        out.push((id as u32, p + il + sl, size));
        p += il + sl + size;
    }
    out
}

/// The blocks of clip.mkv's clusters: (data start, data size) of each SimpleBlock.
fn mkv_blocks(f: &[u8]) -> Vec<Vec<(usize, usize)>> {
    let top = ebml(f, 0, f.len());
    let seg = top.iter().find(|e| e.0 == 0x1853_8067).unwrap();
    ebml(f, seg.1, seg.1 + seg.2)
        .iter()
        .filter(|e| e.0 == 0x1F43_B675)
        .map(|c| {
            ebml(f, c.1, c.1 + c.2)
                .iter()
                .filter(|e| e.0 == 0xA3)
                .map(|e| (e.1, e.2))
                .collect()
        })
        .collect()
}

fn all_packets(d: &mut dyn Demuxer) -> Result<Vec<(u64, Us)>> {
    let mut out = Vec::new();
    loop {
        match d.read() {
            Ok(p) => out.push((p.pos, p.pts)),
            Err(Error::Eof) => return Ok(out),
            Err(e) => return Err(e),
        }
    }
}

#[test]
fn a_damaged_mkv_block_costs_only_itself() {
    let clean = std::fs::read(MKV).unwrap();
    let blocks = mkv_blocks(&clean);
    assert!(blocks.len() >= 3 && blocks[1].len() > 20);
    let all = all_packets(&mut *open(&mem(clean.clone()))).unwrap();
    // A block in the middle of the second cluster with a track number no file can have.
    let (at, _) = blocks[1][10];
    let mut bad = clean.clone();
    bad[at] = 0;
    let got = all_packets(&mut *open(&mem(bad))).unwrap();
    let want: Vec<(u64, Us)> = all.into_iter().filter(|p| p.0 != at as u64).collect();
    assert_eq!(got, want);
}

#[test]
fn damage_at_the_end_of_an_mkv_is_its_end() {
    let clean = std::fs::read(MKV).unwrap();
    let blocks = mkv_blocks(&clean);
    let last = blocks.last().unwrap();
    // The second half of the last cluster overwritten: nothing readable follows.
    let (from, _) = last[last.len() / 2];
    let mut bad = clean.clone();
    bad[from - 2..].fill(0xFF);
    let got = all_packets(&mut *open(&mem(bad))).unwrap();
    let all = all_packets(&mut *open(&mem(clean))).unwrap();
    let want: Vec<(u64, Us)> = all.into_iter().filter(|p| p.0 < from as u64 - 2).collect();
    assert_eq!(got, want);
}

fn data(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn every_packet(d: &mut dyn Demuxer) -> Vec<coreplayer::media::Packet> {
    let mut out = Vec::new();
    loop {
        match d.read() {
            Ok(p) => out.push(p),
            Err(Error::Eof) => return out,
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn a_fork_reads_nothing_to_start_and_streams_like_a_fresh_open() {
    for name in ["clip.mkv", "clip.mp4", "dual.mkv"] {
        let m = mem(data(name));
        let mut d = open(&m);
        let fresh = every_packet(d.as_mut());
        // Used first: sought, narrowed, read from. The fork starts over regardless.
        d.seek(Us::from_secs(9)).unwrap();
        d.select(&[0]);
        d.read().unwrap();
        let before = m.reads.lock().unwrap().len();
        let mut f = d
            .fork_onto(m.clone())
            .unwrap_or_else(|| panic!("{name} forks"));
        assert_eq!(
            m.reads.lock().unwrap().len(),
            before,
            "{name}: forking read the file"
        );
        assert_eq!(f.info(), d.info());
        assert_eq!(f.keyframes(), d.keyframes());
        assert!(
            every_packet(f.as_mut()) == fresh,
            "{name}: a fork's packets differ"
        );
        // Each goes its own way: seeking one doesn't move the other.
        let mut g = d.fork_onto(m.clone()).unwrap();
        let mut h = d.fork_onto(m.clone()).unwrap();
        let kf = g.seek(Us::from_secs(13)).unwrap();
        assert!(kf > Us::from_secs(10), "{name}: {kf}");
        assert!(h.read().unwrap() == fresh[0], "{name}");
        assert!(g.read().unwrap().pts >= kf - Us::from_secs(1), "{name}");
    }
}

#[test]
fn a_fragmented_mp4_does_not_fork() {
    let m = mem(std::fs::read(FRAG).unwrap());
    assert!(open(&m).fork_onto(m.clone()).is_none());
}
