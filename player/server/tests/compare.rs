//! HTTP byte ranges against core-engine, head to head on localhost: the same file, the same
//! player, the same seeks. Prints a table (`cargo test -p core-engine --test compare --
//! --nocapture`); asserts only what must hold everywhere.
//!
//! The test clips are tiny (20 s at 96x64). For real numbers point it at a real film:
//! `CORE_BENCH_FILE=/srv/media/film.mkv cargo test --release -p core-engine --test compare
//! -- --nocapture --ignored`.

#[path = "../../core/tests/common/mod.rs"]
mod common;
mod util;

use common::{Body, Mood, Rng};
use coreplayer::container::{self, Demuxer};
use coreplayer::engine::{Event, Options, SeekMode};
use coreplayer::io::{self, HttpOptions};
use coreplayer::media::{Kind, TrackId};
use coreplayer::stream::CoreStreamDemuxer;
use coreplayer::{Error, Us};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use util::*;

/// A file served over HTTP straight from disk, counting the body bytes sent.
struct Counted {
    file: File,
    len: u64,
    sent: Arc<AtomicU64>,
}

impl Body for Counted {
    fn len(&self) -> u64 {
        self.len
    }
    fn fill(&self, offset: u64, buf: &mut [u8]) {
        self.file.read_exact_at(buf, offset).unwrap();
        self.sent.fetch_add(buf.len() as u64, Ordering::Relaxed);
    }
}

struct Both {
    http: String,
    http_sent: Arc<AtomicU64>,
    mcs: String,
    srv: core_engine::Handle,
}

fn setup(file: &Path) -> Both {
    let sent = Arc::new(AtomicU64::new(0));
    let body = Counted {
        file: File::open(file).unwrap(),
        len: std::fs::metadata(file).unwrap().len(),
        sent: sent.clone(),
    };
    let http = common::serve(Arc::new(body), Mood::Good).url;
    // The film's own folder is the library: nothing is copied.
    let root = file.parent().unwrap();
    let srv = core_engine::Server::bind("127.0.0.1:0", core_engine::Config::new(root))
        .unwrap()
        .spawn();
    let name = file.file_name().unwrap().to_str().unwrap();
    Both {
        http,
        http_sent: sent,
        mcs: srv.url(name),
        srv,
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn p95(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() as f64 * 0.95) as usize).min(v.len() - 1)]
}

#[derive(Default, Debug)]
struct Numbers {
    open_ms: f64,
    reopen_ms: f64,
    seek_med_ms: f64,
    seek_p95_ms: f64,
    read_through_ms: f64,
    wire_bytes: u64,
    player_start_ms: f64,
    player_seek_ms: f64,
}

/// What the player reads: the picture and the first sound track.
fn played(d: &dyn Demuxer) -> Vec<TrackId> {
    let i = d.info();
    i.of_kind(Kind::Video)
        .next()
        .into_iter()
        .chain(i.of_kind(Kind::Audio).next())
        .map(|t| t.id)
        .collect()
}

fn demuxer_numbers(open: &dyn Fn() -> Box<dyn Demuxer>, wire: &dyn Fn() -> u64, n: &mut Numbers) {
    let t = Instant::now();
    let mut d = open();
    n.open_ms = ms(t.elapsed());
    let tracks = played(d.as_ref());
    d.select(&tracks);
    let video = tracks[0];
    let duration = d.info().duration.unwrap_or(Us::from_secs(20));

    // Seeks to scattered places, each until its first picture is in hand.
    let mut rng = Rng::new(42);
    let mut times = Vec::new();
    for _ in 0..24 {
        let to = (rng.next() >> 1) as i64 % duration.0.max(1);
        let t = Instant::now();
        d.seek(Us(to)).unwrap();
        loop {
            match d.read() {
                Ok(p) if p.track == video => break,
                Ok(_) => {}
                Err(Error::Eof) => break,
                Err(e) => panic!("{e}"),
            }
        }
        times.push(ms(t.elapsed()));
    }
    n.seek_med_ms = median(times.clone());
    n.seek_p95_ms = p95(times);
    drop(d);
    // The server counts a connection's last bytes when it sees it close.
    std::thread::sleep(Duration::from_millis(100));

    // Playing it through: what crosses the wire for the tracks played.
    let before = wire();
    let t = Instant::now();
    let mut d = open();
    n.reopen_ms = ms(t.elapsed());
    d.select(&tracks);
    d.seek(Us::ZERO).unwrap();
    loop {
        match d.read() {
            Ok(_) => {}
            Err(Error::Eof) => break,
            Err(e) => panic!("{e}"),
        }
    }
    n.read_through_ms = ms(t.elapsed());
    drop(d);
    std::thread::sleep(Duration::from_millis(100));
    n.wire_bytes = wire() - before;
}

/// The whole player: open to first picture, and seeks past the buffer to first picture.
fn player_numbers(uri: &str, n: &mut Numbers) {
    let opts = Options {
        buffer_ahead: Us::from_secs(2),
        history: Us::from_ms(500),
        start_after: Us::from_ms(300),
        resume_after: Us::from_ms(600),
        ..Options::default()
    };
    let first_frames = |r: &common::Run| {
        r.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, Event::FirstFrame))
            .count()
    };
    let wait_frame = |r: &common::Run, have: usize| {
        let end = Instant::now() + Duration::from_secs(10);
        while first_frames(r) <= have {
            assert!(Instant::now() < end, "no picture: {:?}", r.errors());
            std::thread::sleep(Duration::from_micros(500));
        }
    };
    let t = Instant::now();
    let mut r = common::start(uri, opts);
    wait_frame(&r, 0);
    n.player_start_ms = ms(t.elapsed());
    let duration = r.opened().duration.unwrap_or(Us::from_secs(20));
    let mut times = Vec::new();
    for i in 1..=5i64 {
        // Forward and back by more than the buffer.
        let to = Us(duration.0 * ((i * 37) % 90 + 5) / 100);
        std::thread::sleep(Duration::from_millis(150));
        let have = first_frames(&r);
        let t = Instant::now();
        r.p().seek(to, SeekMode::Exact);
        wait_frame(&r, have);
        times.push(ms(t.elapsed()));
    }
    n.player_seek_ms = median(times);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

fn compare(file: &Path) -> (Numbers, Numbers) {
    let b = setup(file);
    let (mut h, mut m) = (Numbers::default(), Numbers::default());
    let http = b.http.clone();
    demuxer_numbers(
        &|| container::open(io::open(&http, HttpOptions::default()).unwrap()).unwrap(),
        &|| b.http_sent.load(Ordering::Relaxed),
        &mut h,
    );
    let mcs = b.mcs.clone();
    demuxer_numbers(
        &|| Box::new(CoreStreamDemuxer::open(&mcs, HttpOptions::default()).unwrap()),
        &|| b.srv.stats().bytes_out,
        &mut m,
    );
    player_numbers(&b.http, &mut h);
    player_numbers(&b.mcs, &mut m);

    let size = std::fs::metadata(file).unwrap().len();
    println!();
    println!(
        "{}  ({:.1} MB)",
        file.file_name().unwrap().to_string_lossy(),
        size as f64 / 1e6
    );
    println!("                              http      core://");
    let row = |name: &str, a: f64, b: f64, unit: &str| {
        println!("  {name:<26}{a:>8.2}  {b:>8.2}  {unit}");
    };
    row("open", h.open_ms, m.open_ms, "ms");
    row("open again", h.reopen_ms, m.reopen_ms, "ms");
    row(
        "seek→first picture, median",
        h.seek_med_ms,
        m.seek_med_ms,
        "ms",
    );
    row(
        "seek→first picture, p95",
        h.seek_p95_ms,
        m.seek_p95_ms,
        "ms",
    );
    row("read through", h.read_through_ms, m.read_through_ms, "ms");
    row(
        "wire bytes, read through",
        h.wire_bytes as f64 / 1e6,
        m.wire_bytes as f64 / 1e6,
        "MB",
    );
    row(
        "player: open→first picture",
        h.player_start_ms,
        m.player_start_ms,
        "ms",
    );
    row(
        "player: seek→first picture",
        h.player_seek_ms,
        m.player_seek_ms,
        "ms",
    );
    (h, m)
}

#[test]
fn http_against_core_engine() {
    let (h, m) = compare(&data("clip.mkv"));
    assert!(m.wire_bytes > 0 && h.wire_bytes > 0);
    // Two sound tracks, one played: core-engine leaves the other one on the server.
    let (h, m) = compare(&data("dual.mkv"));
    assert!(
        m.wire_bytes < h.wire_bytes,
        "core {} B, http {} B",
        m.wire_bytes,
        h.wire_bytes
    );
}

#[test]
#[ignore = "needs CORE_BENCH_FILE"]
fn http_against_core_engine_on_a_real_film() {
    let f = std::env::var("CORE_BENCH_FILE").expect("CORE_BENCH_FILE");
    compare(Path::new(&f));
}
