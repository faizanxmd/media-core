//! Container demuxer integration tests against real media fixtures.

use crate::common::*;
use coreplayer::container::{self, Demuxer};
use coreplayer::io::{ByteSource, Source};
use coreplayer::media::Kind;
use coreplayer::{Error, Result, Us};
use std::sync::{Arc, Mutex};

const FRAG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/frag.mp4");
const FRAG_SIDX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/frag-sidx.mp4");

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

#[test]
fn fragmented_mp4_reads_and_seeks_like_normal_mp4() {
    let normal = video_times(&mut *open(&mem(std::fs::read(MP4).unwrap())));
    assert_eq!(normal.len(), 480);
    for path in [FRAG, FRAG_SIDX] {
        let m = mem(std::fs::read(path).unwrap());
        let mut d = open(&m);
        assert_eq!(video_times(&mut *d), normal);
        m.reads.lock().unwrap().clear();
        assert_eq!(d.seek(Us::from_ms(16_500)).unwrap(), Us::from_ms(16_005));
        assert!(m.reads.lock().unwrap().iter().all(|&(at, _)| at >= 180_000));
        assert!(d.fork().is_none());
    }
}

#[test]
fn mov_pcm_variants_decode_to_the_expected_tone() {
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
    }
}

#[test]
fn a_fork_reads_nothing_to_start_and_streams_independently() {
    for name in ["clip.mkv", "clip.mp4", "dual.mkv"] {
        let m = mem(
            std::fs::read(format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap(),
        );
        let mut d = open(&m);
        let first = d.read().unwrap();
        d.seek(Us::from_secs(9)).unwrap();
        let before = m.reads.lock().unwrap().len();
        let mut f = d.fork().unwrap_or_else(|| panic!("{name} forks"));
        assert_eq!(m.reads.lock().unwrap().len(), before);
        assert_eq!(f.info(), d.info());
        assert_eq!(f.read().unwrap(), first);
    }
}
