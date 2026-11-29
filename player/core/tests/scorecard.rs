//! Core Player's scorecard: the same measurements every run, each against a budget, so a
//! change that makes it slower or less smooth shows as a number, not a feeling.
//! `scripts/test-player.sh --score` runs it (it is timing-sensitive: run it on an idle machine).
//! The table also goes to target/scorecard.txt.

mod common;

use common::*;
use coreplayer::engine::{Event, Options, Phase, SeekMode};
use coreplayer::sim::SimConfig;
use coreplayer::Us;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Card(Vec<(String, f64, f64, &'static str)>);

impl Card {
    fn add(&mut self, what: &str, value: f64, budget: f64, unit: &'static str) {
        self.0.push((what.to_string(), value, budget, unit));
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn first_frames(r: &Run) -> usize {
    r.events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, Event::FirstFrame))
        .count()
}

/// Milliseconds from a seek to its first picture.
fn seek_ms(r: &Run, to: Us, mode: SeekMode, secs: f64) -> f64 {
    let n = first_frames(r);
    let t = Instant::now();
    r.p().seek(to, mode);
    r.wait(secs, &format!("the picture after a seek to {to}"), |r| {
        first_frames(r) > n
    });
    t.elapsed().as_secs_f64() * 1000.0
}

fn ready(uri: &str, opts: Options, cfg: SimConfig, secs: f64) -> (Run, f64) {
    let t = Instant::now();
    let r = start_on(uri, opts, cfg);
    r.wait(secs, "the first picture", |r| first_frames(r) > 0);
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    r.wait(secs, "ready", |r| r.phase() == Some(Phase::Ready));
    (r, ms)
}

/// Frames dropped and the worst picture-to-sound distance over 2..7 s of plain playback.
fn smoothness(cfg: SimConfig) -> (f64, f64) {
    let (r, _) = ready(MKV, Options::default(), cfg, 5.0);
    r.wait(10.0, "7 s in", |r| {
        r.p().snapshot().position > Us::from_secs(7)
    });
    let w = r.world.lock().unwrap();
    let in_range = |p: &Us| (Us::from_secs(2)..Us::from_secs(7)).contains(p);
    let shown = w.shown.iter().filter(|s| in_range(&s.0)).count() as f64;
    // 24 fps: 120 frames in those 5 s.
    let dropped = (120.0 - shown).max(0.0);
    let sync = worst_sync(&w, Us::from_secs(2), Us::from_secs(7))
        .map_or(f64::NAN, |s| s.0 as f64 / 1000.0);
    (dropped, sync)
}

#[test]
#[ignore = "timing-sensitive: run by scripts/test-player.sh --score"]
fn scorecard() {
    let mut card = Card(Vec::new());
    let runs = 5;

    let mut file = Vec::new();
    let mut close = Vec::new();
    for _ in 0..runs {
        let (mut r, ms) = ready(MKV, Options::default(), SimConfig::default(), 5.0);
        file.push(ms);
        close.push(r.close().as_secs_f64() * 1000.0);
    }
    card.add("start, file", median(file), 400.0, "ms");

    let net = serve(Arc::new(std::fs::read(MKV).unwrap()), Mood::Good);
    let start_net: Vec<f64> = (0..runs)
        .map(|_| ready(&net.url, Options::default(), SimConfig::default(), 5.0).1)
        .collect();
    card.add("start, network", median(start_net), 500.0, "ms");

    let (mut r, _) = ready(MKV, Options::default(), SimConfig::default(), 5.0);
    r.wait(10.0, "6 s in", |r| {
        r.p().snapshot().position > Us::from_secs(6)
    });
    let (mut back, mut far, mut key) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..runs as i64 {
        back.push(seek_ms(
            &r,
            Us::from_ms(3_000 + 100 * i),
            SeekMode::Exact,
            5.0,
        ));
        far.push(seek_ms(
            &r,
            Us::from_ms(15_500 + 100 * i),
            SeekMode::Exact,
            5.0,
        ));
        key.push(seek_ms(
            &r,
            Us::from_ms(9_000 + 100 * i),
            SeekMode::Keyframe,
            5.0,
        ));
    }
    close.push(r.close().as_secs_f64() * 1000.0);
    card.add("seek back, in the buffer", median(back), 250.0, "ms");
    card.add("seek ahead 10 s, exact", median(far), 350.0, "ms");
    card.add("seek, keyframe", median(key), 250.0, "ms");

    let chaos: Vec<f64> = (0..3u64)
        .flat_map(|seed| {
            let s = serve(
                Arc::new(std::fs::read(MKV).unwrap()),
                Mood::Chaos(900 + seed),
            );
            let opts = Options {
                http: small_cache(),
                ..Default::default()
            };
            let (mut r, _) = ready(&s.url, opts, SimConfig::default(), 30.0);
            let v = vec![
                seek_ms(&r, Us::from_secs(14), SeekMode::Exact, 30.0),
                seek_ms(&r, Us::from_secs(4), SeekMode::Exact, 30.0),
            ];
            close.push(r.close().as_secs_f64() * 1000.0);
            v
        })
        .collect();
    card.add("seek, chaotic network", median(chaos), 2_500.0, "ms");

    let (dropped, sync) = smoothness(SimConfig::default());
    card.add("frames dropped in 5 s", dropped, 1.0, "");
    card.add("worst sync", sync, 25.0, "ms");
    let (dropped, sync) = smoothness(SimConfig {
        decode: Duration::from_millis(30),
        reorder: 6,
        audio_report_delay: Duration::from_millis(300),
        ..Default::default()
    });
    card.add("frames dropped in 5 s, slow decoder", dropped, 3.0, "");
    card.add("worst sync, slow decoder", sync, 35.0, "ms");
    let (_, sync) = smoothness(SimConfig {
        passthrough: Vec::new(),
        ..Default::default()
    });
    card.add("worst sync, decoded sound", sync, 25.0, "ms");

    // The sound output dies: how long the speakers are silent.
    let (r, _) = ready(
        MKV,
        Options::default(),
        SimConfig {
            audio_deaths: vec![150],
            ..Default::default()
        },
        5.0,
    );
    r.wait(10.0, "the output died", |r| {
        r.world.lock().unwrap().audio_deaths == 1
    });
    let died = Instant::now();
    let outputs = || r.world.lock().unwrap().audio_outputs;
    r.wait(5.0, "a new output", |_| outputs() == 2);
    let heard_n = r.world.lock().unwrap().heard.len();
    r.wait(5.0, "sound again", |r| {
        r.world.lock().unwrap().heard.len() > heard_n
    });
    card.add(
        "silence after the output dies",
        died.elapsed().as_secs_f64() * 1000.0,
        600.0,
        "ms",
    );

    card.add(
        "close, worst",
        close.iter().cloned().fold(0.0, f64::max),
        300.0,
        "ms",
    );

    let mut table = String::new();
    let mut over = Vec::new();
    for (what, v, budget, unit) in &card.0 {
        let mark = if v.is_nan() || v > budget {
            "OVER"
        } else {
            "ok"
        };
        if mark == "OVER" {
            over.push(what.clone());
        }
        table += &format!("{what:<40} {v:>8.1} {unit:<2}  budget {budget:>7.1}  {mark}\n");
    }
    print!("{table}");
    let out = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/scorecard.txt");
    let _ = std::fs::write(out, &table);
    assert!(over.is_empty(), "over budget: {over:?}");
}
