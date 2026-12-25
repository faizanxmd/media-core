//! The player treated badly on purpose: a server that fails in every way at random, a file
//! past 4 GiB, storms of seeks, pauses and track changes on badly behaved hardware, and
//! players closed at random moments. Every run is seeded, so a failure repeats.

use crate::common;

use common::*;
use playback::player::{Event, Options, Phase, SeekMode};
use playback::sim::SimConfig;
use shared::bytes::HttpOptions;
use shared::media::TrackId;
use shared::Us;
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---- A file past 4 GiB ----

/// clip.mkv with this many empty bytes before its first cluster, so every picture and sound
/// sits past the 4 GiB mark. The cue and seek positions are rewritten to match.
const GAP: u64 = 5 << 30;

/// A file that is mostly a gap of zeros, kept as the bytes before it and after it.
struct Big {
    head: Vec<u8>,
    gap: u64,
    tail: Vec<u8>,
}

impl Body for Big {
    fn len(&self) -> u64 {
        self.head.len() as u64 + self.gap + self.tail.len() as u64
    }
    fn fill(&self, mut offset: u64, buf: &mut [u8]) {
        let (h, g) = (self.head.len() as u64, self.gap);
        for b in buf.iter_mut() {
            *b = if offset < h {
                self.head[offset as usize]
            } else if offset < h + g {
                0
            } else {
                self.tail[(offset - h - g) as usize]
            };
            offset += 1;
        }
    }
}

/// An EBML element ID: its length is in its first byte's leading zeros.
fn read_id(b: &[u8], p: usize) -> (u32, usize) {
    let n = b[p].leading_zeros() as usize + 1;
    let id = b[p..p + n].iter().fold(0u32, |a, x| a << 8 | *x as u32);
    (id, n)
}

fn read_size(b: &[u8], p: usize) -> (u64, usize) {
    let n = b[p].leading_zeros() as usize + 1;
    let first = (b[p] as u64) & (0xFF >> n);
    let v = b[p + 1..p + n]
        .iter()
        .fold(first, |a, x| a << 8 | *x as u64);
    (v, n)
}

/// (id, start, header length, payload length) of the elements in `b[from..to]`.
fn children(b: &[u8], from: usize, to: usize) -> Vec<(u32, usize, usize, usize)> {
    let mut out = Vec::new();
    let mut p = from;
    while p < to {
        let (id, il) = read_id(b, p);
        let (size, sl) = read_size(b, p + il);
        out.push((id, p, il + sl, size as usize));
        p += il + sl + size as usize;
    }
    out
}

fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    b[id.leading_zeros() as usize / 8..].to_vec()
}

/// The shortest EBML size for `v`.
fn size_bytes(v: u64) -> Vec<u8> {
    let n = (1..=8).find(|n| v < (1u64 << (7 * n)) - 1).unwrap();
    // The marker bit just above the value says the length.
    (v | 1 << (7 * n)).to_be_bytes()[8 - n..].to_vec()
}

fn elem(id: u32, payload: &[u8]) -> Vec<u8> {
    [
        id_bytes(id),
        size_bytes(payload.len() as u64),
        payload.to_vec(),
    ]
    .concat()
}

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const VOID: u32 = 0xEC;
const CLUSTER: u32 = 0x1F43_B675;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;

fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |a, x| a << 8 | *x as u64)
}

/// The cues with every cluster position moved by `by`, written as 8-byte numbers.
fn moved_cues(b: &[u8], from: usize, to: usize, by: u64) -> Vec<u8> {
    let mut out = Vec::new();
    for (id, p, hl, size) in children(b, from, to) {
        let body = p + hl..p + hl + size;
        match id {
            CUE_POINT | CUE_TRACK_POSITIONS => {
                out.extend(elem(id, &moved_cues(b, body.start, body.end, by)))
            }
            CUE_CLUSTER_POSITION => out.extend(elem(id, &(uint(&b[body]) + by).to_be_bytes())),
            _ => out.extend_from_slice(&b[p..body.end]),
        }
    }
    out
}

fn big_mkv() -> Big {
    let f = std::fs::read(MKV).unwrap();
    let top = children(&f, 0, f.len());
    let (sid, seg, shl, _) = top[1];
    assert_eq!(sid, SEGMENT);
    let data0 = seg + shl;
    let kids = children(&f, data0, f.len());
    assert_eq!(
        (kids[0].0, kids[1].0),
        (SEEK_HEAD, VOID),
        "SeekHead then Void"
    );
    let first = kids.iter().find(|k| k.0 == CLUSTER).unwrap().1;
    let cues = kids.iter().find(|k| k.0 == CUES).unwrap();
    assert!(
        cues.1 > first && cues.1 + cues.2 + cues.3 == f.len(),
        "Cues last"
    );
    // Everything from the first cluster on moves by the gap and its Void header.
    let moved = 9 + GAP;
    let c = (first - data0) as u64;

    let (_, sh, shl, shs) = kids[0];
    let mut seeks = Vec::new();
    for (_, p, hl, size) in children(&f, sh + shl, sh + shl + shs) {
        let mut id = Vec::new();
        let mut pos = 0;
        for (cid, cp, chl, cs) in children(&f, p + hl, p + hl + size) {
            match cid {
                SEEK_ID => id = f[cp + chl..cp + chl + cs].to_vec(),
                SEEK_POSITION => pos = uint(&f[cp + chl..cp + chl + cs]),
                _ => {}
            }
        }
        if pos >= c {
            pos += moved;
        }
        let entry = [elem(SEEK_ID, &id), elem(SEEK_POSITION, &pos.to_be_bytes())].concat();
        seeks.extend(elem(SEEK, &entry));
    }
    let seek_head = elem(SEEK_HEAD, &seeks);
    // The new SeekHead takes room from the Void after it, so nothing else moves.
    let room = kids[2].1 - sh;
    let fill = room - seek_head.len();
    let void = elem(VOID, &vec![0; fill - 2]);
    assert_eq!(void.len(), fill, "Void fits in one size byte");

    let mut head = f[..seg + 4].to_vec();
    let mut body = [seek_head, void, f[kids[2].1..first].to_vec()].concat();
    body.extend([VOID as u8, 0x01]);
    body.extend(&GAP.to_be_bytes()[1..]);
    let mut tail = f[first..cues.1].to_vec();
    tail.extend(elem(CUES, &moved_cues(&f, cues.1 + cues.2, f.len(), moved)));
    let segment_size = body.len() as u64 + GAP + tail.len() as u64;
    head.push(0x01);
    head.extend(&segment_size.to_be_bytes()[1..]);
    head.extend(body);
    Big {
        head,
        gap: GAP,
        tail,
    }
}

/// The big file on disk, sparse: the gap takes no space. Deleted on drop.
struct SparseFile(std::path::PathBuf);

impl SparseFile {
    fn new(big: &Big, name: &str) -> SparseFile {
        let path = std::env::temp_dir().join(format!("coreplayer-{}-{name}", std::process::id()));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&big.head).unwrap();
        f.seek(SeekFrom::Current(big.gap as i64)).unwrap();
        f.write_all(&big.tail).unwrap();
        SparseFile(path)
    }
}

impl Drop for SparseFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Plays from the start, then seeks about, and checks every landing.
fn plays_and_seeks(uri: &str, opts: Options, secs: f64) {
    let mut r = start(uri, opts);
    r.wait(secs, "ready", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(r.p().snapshot().duration.map(|d| d.0 / 100_000), Some(200));
    r.wait(secs, "a second of frames", |r| r.shown_from(Us::ZERO) >= 24);
    for (to, mode) in [
        (Us::from_ms(12_500), SeekMode::Exact),
        (Us::from_secs(3), SeekMode::Exact),
        (Us::from_secs(16), SeekMode::Keyframe),
        (Us::from_ms(7_250), SeekMode::Exact),
    ] {
        let from = r.world.lock().unwrap().shown.len();
        r.p().seek(to, mode);
        let land = to - Us::from_secs(2);
        r.wait(secs, &format!("frames after a seek to {to}"), |r| {
            let w = r.world.lock().unwrap();
            w.shown[from..].iter().filter(|s| s.0 >= land).count() >= 12
        });
        let w = r.world.lock().unwrap();
        let first = w.shown[from..].iter().find(|s| s.0 >= land).unwrap().0;
        if mode == SeekMode::Exact {
            assert!(
                first >= to - Us::from_ms(42),
                "seek to {to} showed {first} first"
            );
        }
    }
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn the_big_file_is_what_it_should_be() {
    let big = big_mkv();
    assert!(Body::len(&big) > 5 << 30);
    let src = streaming::open(
        &SparseFile::new(&big, "check").0.to_string_lossy(),
        HttpOptions::default(),
    )
    .unwrap();
    let mut b = vec![0u8; 64];
    // The first cluster, just past the gap.
    let at = big.head.len() as u64 + GAP;
    src.read_at(at, &mut b).unwrap();
    assert_eq!(&b[..4], &CLUSTER.to_be_bytes());
}

#[test]
#[ignore = "slow soak"]
fn plays_a_file_past_4_gib() {
    let f = SparseFile::new(&big_mkv(), "play");
    plays_and_seeks(&f.0.to_string_lossy(), Options::default(), 5.0);
}

#[test]
#[ignore = "slow soak"]
fn plays_a_file_past_4_gib_over_the_network() {
    let s = serve(Arc::new(big_mkv()), Mood::Good);
    plays_and_seeks(&s.url, Options::default(), 5.0);
}

/// clip.mp4 with the same gap before its media data, as a 64-bit `free` box: the chunk
/// tables become `co64`, the 64-bit kind big files have.
fn big_mp4() -> Big {
    let f = std::fs::read(MP4).unwrap();
    let top = boxes(&f, 0, f.len());
    let find = |t: &[u8; 4]| *top.iter().find(|b| &b.0 == t).unwrap();
    let (ftyp, moov, mdat) = (find(b"ftyp"), find(b"moov"), find(b"mdat"));
    assert!(moov.1 < mdat.1, "moov first");
    // The tables' size doesn't depend on the offsets in them: build once to measure.
    let size = mp4_tables(&f, moov.1 + 8, moov.1 + moov.2, 0).len() + 8;
    let new_mdat = (ftyp.2 + size + 16) as u64 + GAP;
    let shift = new_mdat - mdat.1 as u64;
    let mut head = f[ftyp.1..ftyp.1 + ftyp.2].to_vec();
    head.extend(boxed(
        b"moov",
        &mp4_tables(&f, moov.1 + 8, moov.1 + moov.2, shift),
    ));
    head.extend(1u32.to_be_bytes());
    head.extend(b"free");
    head.extend((16 + GAP).to_be_bytes());
    Big {
        head,
        gap: GAP,
        tail: f[mdat.1..mdat.1 + mdat.2].to_vec(),
    }
}

/// (type, start, size) of the MP4 boxes in `b[from..to]` (32-bit sizes only).
fn boxes(b: &[u8], from: usize, to: usize) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut p = from;
    while p < to {
        let size = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        out.push((b[p + 4..p + 8].try_into().unwrap(), p, size));
        p += size;
    }
    out
}

fn boxed(t: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    [&(payload.len() as u32 + 8).to_be_bytes()[..], t, payload].concat()
}

/// The boxes in `b[from..to]` with every `stco` turned into a `co64` moved by `shift`.
fn mp4_tables(b: &[u8], from: usize, to: usize, shift: u64) -> Vec<u8> {
    let mut out = Vec::new();
    for (t, p, size) in boxes(b, from, to) {
        match &t {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                out.extend(boxed(&t, &mp4_tables(b, p + 8, p + size, shift)))
            }
            b"stco" => {
                let n = u32::from_be_bytes(b[p + 12..p + 16].try_into().unwrap()) as usize;
                let mut c = b[p + 8..p + 16].to_vec();
                for i in 0..n {
                    let at = p + 16 + 4 * i;
                    let off = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as u64;
                    c.extend((off + shift).to_be_bytes());
                }
                out.extend(boxed(b"co64", &c));
            }
            _ => out.extend_from_slice(&b[p..p + size]),
        }
    }
    out
}

#[test]
#[ignore = "slow soak"]
fn plays_an_mp4_past_4_gib() {
    let f = SparseFile::new(&big_mp4(), "play-mp4");
    plays_and_seeks(&f.0.to_string_lossy(), Options::default(), 5.0);
}

#[test]
#[ignore = "slow soak"]
fn plays_an_mp4_past_4_gib_over_the_network() {
    let s = serve(Arc::new(big_mp4()), Mood::Good);
    plays_and_seeks(&s.url, Options::default(), 5.0);
}

#[test]
#[ignore = "slow soak"]
fn plays_indexed_fragmented_mp4s() {
    let dir = CLIPS;
    std::thread::scope(|sc| {
        for file in ["frag.mp4", "frag-sidx.mp4"] {
            sc.spawn(move || {
                let s = serve(
                    Arc::new(std::fs::read(format!("{dir}/{file}")).unwrap()),
                    Mood::Good,
                );
                plays_and_seeks(&s.url, Options::default(), 5.0);
            });
        }
    });
}

// ---- The network at its worst ----

fn chaos_opts() -> Options {
    Options {
        http: small_cache(),
        ..Default::default()
    }
}

#[test]
#[ignore = "slow soak"]
fn reads_exactly_through_chaos() {
    let data = Arc::new(pattern(6 << 20));
    std::thread::scope(|sc| {
        for seed in seeds(1, 3) {
            let data = data.clone();
            sc.spawn(move || {
                let s = serve(data.clone(), Mood::Chaos(seed));
                let src = streaming::open(&s.url, small_cache()).unwrap();
                let mut rng = Rng::new(seed);
                let mut buf = vec![0u8; 40_000];
                let mut at = 0usize;
                for _ in 0..40 {
                    // Mostly onwards, as playback reads; sometimes a jump anywhere.
                    if rng.chance(25) {
                        at = rng.below(data.len());
                    }
                    let n = src
                        .read_at(at as u64, &mut buf)
                        .unwrap_or_else(|e| panic!("seed {seed}: read at {at}: {e}"));
                    assert!(n > 0 || at == data.len());
                    assert_eq!(&buf[..n], &data[at..at + n], "seed {seed}: bytes at {at}");
                    at = (at + n + rng.below(200_000)).min(data.len());
                }
            });
        }
    });
}

#[test]
#[ignore = "slow soak"]
fn plays_and_seeks_through_chaos() {
    let data = Arc::new(std::fs::read(MKV).unwrap());
    std::thread::scope(|sc| {
        for seed in seeds(11, 2) {
            let data = data.clone();
            sc.spawn(move || {
                let s = serve(data, Mood::Chaos(seed));
                plays_and_seeks(&s.url, chaos_opts(), 25.0);
            });
        }
    });
}

#[test]
#[ignore = "slow soak"]
fn plays_a_file_past_4_gib_through_chaos() {
    let s = serve(Arc::new(big_mkv()), Mood::Chaos(21));
    plays_and_seeks(&s.url, chaos_opts(), 25.0);
}

// ---- Storms ----

/// Hardware that misbehaves in one way or another.
fn profiles() -> Vec<(&'static str, SimConfig)> {
    let d = SimConfig::default;
    vec![
        ("plain", d()),
        (
            "slow decoder, late sound reports",
            SimConfig {
                decode: Duration::from_millis(30),
                reorder: 6,
                audio_report_delay: Duration::from_millis(300),
                ..d()
            },
        ),
        (
            "stale reports after pauses",
            SimConfig {
                stale_report_after_pause: true,
                audio_report_delay: Duration::from_millis(150),
                ..d()
            },
        ),
        (
            "decoder freezes on some seeks",
            SimConfig {
                freeze_after_flush: vec![3, 6],
                ..d()
            },
        ),
        (
            "no passthrough",
            SimConfig {
                passthrough: Vec::new(),
                dolby_vision: false,
                ..d()
            },
        ),
        (
            "passthrough refused",
            SimConfig {
                refuse_passthrough: true,
                ..d()
            },
        ),
        (
            "codec errors, dying sound, hiccups",
            SimConfig {
                video_errors: vec![150, 400],
                audio_deaths: vec![200, 900],
                hiccups: Some((60, Duration::from_millis(200))),
                ..d()
            },
        ),
    ]
}

/// Tracks of a kind, from the Opened event.
fn tracks(r: &Run, audio: bool) -> Vec<TrackId> {
    r.events
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match e {
            Event::Opened(o) => Some(o.clone()),
            _ => None,
        })
        .map(|o| {
            o.tracks
                .iter()
                .filter(|t| (t.kind == shared::media::Kind::Audio) == audio)
                .filter(|t| audio || t.kind == shared::media::Kind::Subtitle)
                .map(|t| t.id)
                .collect()
        })
        .unwrap_or_default()
}

/// `n` random commands, fast, with now and then a breath between them.
fn storm(r: &Run, rng: &mut Rng, n: usize) {
    let audio = tracks(r, true);
    let subs = tracks(r, false);
    for _ in 0..n {
        let p = r.p();
        match rng.below(100) {
            0..=29 => p.seek(
                Us::from_ms(rng.below(26_000) as i64 - 2_000),
                SeekMode::Exact,
            ),
            30..=49 => p.seek(Us::from_ms(rng.below(22_000) as i64), SeekMode::Keyframe),
            50..=59 => p.pause(),
            60..=74 => p.play(),
            75..=82 if !audio.is_empty() => p.select_audio(audio[rng.below(audio.len())]),
            83..=92 => p.select_subtitle(match rng.below(subs.len() + 1) {
                0 => None,
                i => Some(subs[i - 1]),
            }),
            _ => p.set_volume(rng.below(101) as f32 / 100.0),
        }
        let pause = match rng.below(10) {
            0..=3 => 0,
            4..=7 => rng.below(60),
            _ => 100 + rng.below(400),
        };
        std::thread::sleep(Duration::from_millis(pause as u64));
    }
}

/// After whatever came before: one last seek must land and play on, in sync.
fn settles(r: &mut Run, what: &str) {
    let to = Us::from_secs(6);
    r.p().play();
    let from = r.world.lock().unwrap().shown.len();
    let t = Instant::now();
    r.p().seek(to, SeekMode::Exact);
    r.wait(10.0, &format!("{what}: playing after the last seek"), |r| {
        let s = r.p().snapshot();
        if !(s.phase == Some(Phase::Ready) && s.playing && s.position > to + Us::from_ms(1_500)) {
            return false;
        }
        let w = r.world.lock().unwrap();
        w.shown[from..]
            .iter()
            .any(|f| (to - Us::from_ms(42)..to + Us::from_ms(200)).contains(&f.0))
    });
    let settled = t.elapsed();
    let w = r.world.lock().unwrap();
    // From the seek's first picture: frames released before the seek took effect may come
    // between asking and it happening.
    let after: Vec<Us> = w.shown[from..]
        .iter()
        .map(|s| s.0)
        .skip_while(|p| !(to - Us::from_ms(42)..to + Us::from_ms(200)).contains(p))
        .collect();
    // 36 frames of film went by. A slow decoder on a busy machine shows fewer, never a handful.
    assert!(
        after.len() >= 20,
        "{what}: {} frames after the last seek",
        after.len()
    );
    // A decoder replaced right after the seek restarts where the clock is: a frame or two
    // may show again, but nothing older.
    assert!(
        after.windows(2).all(|p| p[1] > p[0] - Us::from_ms(50)),
        "{what}: frames out of order after the last seek: {:?}",
        &after[..after.len().min(40)]
    );
    let sync = worst_sync(&w, to + Us::from_ms(500), to + Us::from_ms(1_500));
    drop(w);
    assert!(
        sync.is_none_or(|s| s < Us::from_ms(45)),
        "{what}: picture and sound {sync:?} apart after the last seek"
    );
    let pos = r.p().snapshot().position;
    assert!(pos <= Us::from_secs(21), "{what}: position {pos}");
    assert!(r.errors().is_empty(), "{what}: {:?}", r.errors());
    let closed = r.close();
    assert!(
        closed < Duration::from_secs(1),
        "{what}: close took {closed:?}"
    );
    eprintln!("{what}: settled in {settled:?}");
}

#[test]
#[ignore = "slow soak"]
fn storms_on_bad_hardware() {
    std::thread::scope(|sc| {
        for (i, (name, cfg)) in profiles().into_iter().enumerate() {
            for seed in seeds(0, 2) {
                let cfg = cfg.clone();
                sc.spawn(move || {
                    let what = format!("{name}, seed {seed}");
                    let mut r = start_on(MKV, Options::default(), cfg);
                    r.wait(5.0, &format!("{what}: ready"), |r| {
                        r.phase() == Some(Phase::Ready)
                    });
                    storm(&r, &mut Rng::new(100 * i as u64 + seed), 40);
                    settles(&mut r, &what);
                });
            }
        }
    });
}

#[test]
#[ignore = "slow soak"]
fn storms_before_the_file_is_even_open() {
    std::thread::scope(|sc| {
        for seed in seeds(0, 6) {
            sc.spawn(move || {
                let what = format!("seed {seed}");
                let mut r = start(MKV, Options::default());
                storm(&r, &mut Rng::new(seed + 50), 15);
                settles(&mut r, &what);
            });
        }
    });
}

#[test]
#[ignore = "slow soak"]
fn storms_on_mp4_and_a_long_gop() {
    std::thread::scope(|sc| {
        for (uri, seed) in [(MP4, 7u64), (LONG_GOP, 8), (GAP_CLIP, 9)] {
            sc.spawn(move || {
                let what = format!("{uri}, seed {seed}");
                let mut r = start(uri, Options::default());
                r.wait(5.0, &format!("{what}: ready"), |r| {
                    r.phase() == Some(Phase::Ready)
                });
                storm(&r, &mut Rng::new(seed), 40);
                settles(&mut r, &what);
            });
        }
    });
}

const GAP_CLIP: &str = common::GAP;

#[test]
#[ignore = "slow soak"]
fn storms_through_chaos() {
    let data = Arc::new(std::fs::read(MKV).unwrap());
    std::thread::scope(|sc| {
        for seed in seeds(31, 2) {
            let data = data.clone();
            sc.spawn(move || {
                let what = format!("chaos seed {seed}");
                let s = serve(data, Mood::Chaos(seed));
                let mut r = start(&s.url, chaos_opts());
                r.wait(25.0, &format!("{what}: ready"), |r| {
                    r.phase() == Some(Phase::Ready)
                });
                storm(&r, &mut Rng::new(seed), 30);
                settles_slowly(&mut r, &what);
            });
        }
    });
}

/// `settles`, with time for the network to come back.
fn settles_slowly(r: &mut Run, what: &str) {
    let to = Us::from_secs(6);
    r.p().play();
    r.p().seek(to, SeekMode::Exact);
    r.wait(30.0, &format!("{what}: playing after the last seek"), |r| {
        let s = r.p().snapshot();
        s.phase == Some(Phase::Ready) && s.playing && s.position > to + Us::from_ms(1_500)
    });
    assert!(r.errors().is_empty(), "{what}: {:?}", r.errors());
    let closed = r.close();
    assert!(
        closed < Duration::from_secs(1),
        "{what}: close took {closed:?}"
    );
}

// ---- Closing at any moment ----

#[test]
#[ignore = "slow soak"]
fn closing_at_any_moment_is_quick() {
    std::thread::scope(|sc| {
        for worker in 0..8u64 {
            sc.spawn(move || {
                let mut rng = Rng::new(77 + worker);
                for j in 0..5 {
                    let i = worker * 5 + j;
                    let mut r = start(MKV, Options::default());
                    let life = rng.below(700) as u64;
                    if rng.chance(50) {
                        let n = 1 + rng.below(6);
                        storm(&r, &mut rng, n);
                    }
                    std::thread::sleep(Duration::from_millis(life));
                    let t = r.close();
                    assert!(
                        t < Duration::from_millis(500),
                        "run {i}: close took {t:?} after {life} ms"
                    );
                }
            });
        }
    });
}

#[test]
#[ignore = "slow soak"]
fn closing_while_the_network_misbehaves_is_quick() {
    let data = Arc::new(std::fs::read(MKV).unwrap());
    std::thread::scope(|sc| {
        for i in 0..12u64 {
            let data = data.clone();
            sc.spawn(move || {
                let mut rng = Rng::new(78 + i);
                let s = serve(data, Mood::Chaos(500 + i));
                let mut r = start(&s.url, chaos_opts());
                std::thread::sleep(Duration::from_millis(rng.below(1500) as u64));
                if rng.chance(50) {
                    storm(&r, &mut rng, 3);
                }
                let t = r.close();
                assert!(t < Duration::from_millis(500), "run {i}: close took {t:?}");
            });
        }
    });
}

// ---- Hardware failing mid-film ----

/// The media time last heard.
fn heard(r: &Run) -> Us {
    r.world
        .lock()
        .unwrap()
        .heard
        .last()
        .map_or(Us::ZERO, |h| h.1)
}

#[test]
#[ignore = "slow soak"]
fn a_sound_output_that_dies_is_replaced() {
    std::thread::scope(|sc| {
        for passthrough in [true, false] {
            sc.spawn(move || {
                let what = if passthrough {
                    "passthrough"
                } else {
                    "decoded"
                };
                let cfg = SimConfig {
                    audio_deaths: vec![60],
                    passthrough: if passthrough {
                        SimConfig::default().passthrough
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                };
                let mut r = start_on(MKV, Options::default(), cfg);
                r.wait(10.0, &format!("{what}: the output died"), |r| {
                    r.world.lock().unwrap().audio_deaths == 1
                });
                let died = r.p().snapshot().position;
                r.wait(10.0, &format!("{what}: sound 3 s on"), |r| {
                    heard(r) > died + Us::from_secs(3)
                });
                let w = r.world.lock().unwrap();
                assert_eq!(w.audio_outputs, 2, "{what}");
                let sync = worst_sync(&w, died + Us::from_ms(1_500), died + Us::from_secs(3));
                drop(w);
                assert!(
                    sync.is_some_and(|s| s < Us::from_ms(45)),
                    "{what}: picture and sound {sync:?} apart after the new output"
                );
                let path = r.p().snapshot().stats.audio_path;
                assert_eq!(path.contains("TV"), passthrough, "{what}: {path}");
                assert!(r.errors().is_empty(), "{what}: {:?}", r.errors());
                r.close();
            });
        }
    });
}

#[test]
#[ignore = "slow soak"]
fn sound_that_keeps_dying_is_given_up_and_the_film_fails() {
    let cfg = SimConfig {
        audio_deaths: (1..400).map(|i| i * 25).collect(),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    // Failed, not silent: the app hands the film to ExoPlayer at the same place.
    r.wait(15.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert_eq!(r.errors().len(), 1, "{:?}", r.errors());
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn a_codec_error_mid_film_gets_a_new_decoder() {
    let cfg = SimConfig {
        video_errors: vec![80],
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(10.0, "the codec error", |r| {
        r.world.lock().unwrap().video_failures == 1
    });
    let from = r.world.lock().unwrap().shown.len();
    let at = r.p().snapshot().position;
    r.wait(10.0, "3 s on", |r| {
        r.p().snapshot().position > at + Us::from_secs(3)
    });
    let w = r.world.lock().unwrap();
    assert_eq!(w.video_decoders, 2);
    let after: Vec<Us> = w.shown[from..].iter().map(|s| s.0).collect();
    assert!(after.len() >= 48, "{} frames after", after.len());
    assert!(
        after.windows(2).all(|p| p[0] < p[1]),
        "out of order: {after:?}"
    );
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
#[ignore = "slow soak"]
fn a_decoder_that_always_fails_fails_cleanly() {
    let cfg = SimConfig {
        video_errors: (1..5_000).collect(),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(10.0, "failed", |r| r.phase() == Some(Phase::Failed));
    assert!(
        r.errors().iter().any(|e| e.starts_with("platform")),
        "{:?}",
        r.errors()
    );
    assert!(r.world.lock().unwrap().video_decoders <= 5);
    assert!(r.close() < Duration::from_secs(1));
}

#[test]
#[ignore = "slow soak"]
fn decoding_hiccups_are_not_mistaken_for_a_stall() {
    let cfg = SimConfig {
        hiccups: Some((40, Duration::from_millis(400))),
        ..Default::default()
    };
    let mut r = start_on(MKV, Options::default(), cfg);
    r.wait(15.0, "8 s in", |r| {
        r.p().snapshot().position > Us::from_secs(8)
    });
    let s = r.p().snapshot();
    assert_eq!(s.stats.video_stalls, 0);
    assert_eq!(r.world.lock().unwrap().decoder_flushes, 1, "restarted");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}
