//! `mcplay play`: the whole engine on simulated hardware, in real time, with a report.
//!
//!   mcplay play <file|url> [--for 20] [--start 600] [--seek 5:3600 …] [--pause 8:2 …]
//!                          [--decode-ms 6] [--no-dv] [--no-passthrough] [--audio A:N] [--subs A:N]
//!                          [--sidecar file.srt] [--prewarm 5]
//!                          [--scrub A:B …] [--scrub-burst A:FROM:TO:N] [--commit A:B]
//!
//! `--seek A:B` seeks to B seconds when A seconds have passed; `--pause A:D` pauses at A for D.
//! Times count from Play.
//!
//! `--prewarm S` plays a title page left open for S seconds: the film is prewarmed (opened,
//! sought, its start loaded) and then Play is pressed; the report says how long Play took to
//! the first picture. Without it the film is opened at Play, cold.
//!
//! `--scrub A:B` drags to B at A (a preview: the keyframe alone); `--scrub-burst A:F:T:N`
//! drags from F to T in N steps 50 ms apart from A; `--commit A:B` lets go at B and plays on.

use coreplayer::engine::{Event, Listener, Options, Player, Prewarm, PrewarmState, SeekMode};
use coreplayer::sim::{SimConfig, SimPlatform};
use coreplayer::{Error, Us};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

enum Act {
    Seek(Us),
    Pause(Duration),
    Audio(u32),
    Subs(u32),
    Scrub(Us),
    Commit(Us),
}

pub fn run(a: &[String]) -> coreplayer::Result<()> {
    let uri = a
        .first()
        .ok_or_else(|| Error::malformed("no file"))?
        .clone();
    let mut secs = 20.0;
    let mut opts = Options {
        http: crate::http_options(),
        ..Default::default()
    };
    let mut cfg = SimConfig::default();
    let mut plan: Vec<(f64, Act)> = Vec::new();
    let mut prewarm: Option<f64> = None;
    let mut i = 1;
    let num = |s: Option<&String>| -> coreplayer::Result<f64> {
        s.and_then(|x| x.parse().ok())
            .ok_or_else(|| Error::malformed("expected a number"))
    };
    let pair = |s: Option<&String>| -> coreplayer::Result<(f64, f64)> {
        let s = s.ok_or_else(|| Error::malformed("expected A:B"))?;
        let (x, y) = s
            .split_once(':')
            .ok_or_else(|| Error::malformed("expected A:B"))?;
        Ok((
            x.parse().map_err(|_| Error::malformed("A"))?,
            y.parse().map_err(|_| Error::malformed("B"))?,
        ))
    };
    while i < a.len() {
        match a[i].as_str() {
            "--for" => secs = num(a.get(i + 1))?,
            "--start" => opts.start_at = Us::from_secs_f64(num(a.get(i + 1))?),
            "--decode-ms" => cfg.decode = Duration::from_secs_f64(num(a.get(i + 1))? / 1000.0),
            "--seek" => {
                let (at, to) = pair(a.get(i + 1))?;
                plan.push((at, Act::Seek(Us::from_secs_f64(to))));
            }
            "--pause" => {
                let (at, d) = pair(a.get(i + 1))?;
                plan.push((at, Act::Pause(Duration::from_secs_f64(d))));
            }
            "--prewarm" => prewarm = Some(num(a.get(i + 1))?),
            "--scrub" => {
                let (at, to) = pair(a.get(i + 1))?;
                plan.push((at, Act::Scrub(Us::from_secs_f64(to))));
            }
            "--commit" => {
                let (at, to) = pair(a.get(i + 1))?;
                plan.push((at, Act::Commit(Us::from_secs_f64(to))));
            }
            "--scrub-burst" => {
                let bad = || Error::malformed("expected A:FROM:TO:N");
                let v: Vec<f64> = a
                    .get(i + 1)
                    .ok_or_else(bad)?
                    .split(':')
                    .map(|x| x.parse().map_err(|_| bad()))
                    .collect::<coreplayer::Result<_>>()?;
                let [at, from, to, n] = v[..] else {
                    return Err(bad());
                };
                let n = (n as usize).max(1);
                for k in 0..n {
                    let f = if n == 1 {
                        1.0
                    } else {
                        k as f64 / (n - 1) as f64
                    };
                    let t = from + (to - from) * f;
                    plan.push((at + 0.05 * k as f64, Act::Scrub(Us::from_secs_f64(t))));
                }
            }
            "--audio" => {
                let (at, t) = pair(a.get(i + 1))?;
                plan.push((at, Act::Audio(t as u32)));
            }
            "--subs" => {
                let (at, t) = pair(a.get(i + 1))?;
                plan.push((at, Act::Subs(t as u32)));
            }
            "--sidecar" => {
                let f = a
                    .get(i + 1)
                    .ok_or_else(|| Error::malformed("--sidecar needs a file"))?;
                let ext = f.rsplit('.').next().unwrap_or("");
                let codec = coreplayer::subtitle::Sidecar::codec_for(ext)
                    .ok_or_else(|| Error::unsupported("sidecar type"))?;
                opts.sidecars.push(coreplayer::subtitle::Sidecar {
                    uri: f.clone(),
                    codec,
                    language: "en".into(),
                    name: "sidecar".into(),
                    forced: false,
                    hearing_impaired: false,
                });
            }
            "--no-dv" => {
                cfg.dolby_vision = false;
                i -= 1;
            }
            "--no-passthrough" => {
                cfg.passthrough.clear();
                i -= 1;
            }
            x => return Err(Error::malformed(format!("unknown option {x}"))),
        }
        i += 2;
    }
    plan.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());

    let platform = Arc::new(SimPlatform::new(cfg));
    let world = platform.world.clone();
    let t0 = Instant::now();
    let first_frame: Arc<Mutex<Option<Instant>>> = Arc::default();
    let ff = first_frame.clone();
    let log: Arc<dyn Listener> = Arc::new(move |e: Event| {
        let t = t0.elapsed().as_secs_f64();
        if matches!(e, Event::FirstFrame) {
            ff.lock().unwrap().get_or_insert_with(Instant::now);
        }
        match e {
            Event::Opened(o) => {
                println!(
                    "{t:7.3}  opened: {} tracks, video {:?} audio {:?} subs {:?}",
                    o.tracks.len(),
                    o.video,
                    o.audio,
                    o.subtitle
                );
                for tr in &o.tracks {
                    println!(
                        "           #{} {:?} {} {:?} {}{}",
                        tr.id,
                        tr.kind,
                        tr.codec,
                        tr.language,
                        tr.name,
                        if tr.playable { "" } else { "  (not playable)" }
                    );
                }
            }
            Event::Cues(c) => {
                let s: Vec<String> = c
                    .iter()
                    .map(|c| match &c.body {
                        coreplayer::subtitle::Body::Text { text, .. } => format!("{:?}", text),
                        coreplayer::subtitle::Body::Bitmap(b) => {
                            format!("[{}x{} at {},{}]", b.width, b.height, b.x, b.y)
                        }
                    })
                    .collect();
                println!(
                    "{t:7.3}  cues: {}",
                    if s.is_empty() {
                        "-".into()
                    } else {
                        s.join(" | ")
                    }
                );
            }
            e => println!("{t:7.3}  {e:?}"),
        }
    });
    let (player, pressed) = match prewarm {
        Some(wait) => {
            println!("  0.000  > title page: prewarming");
            let pw = Prewarm::start(&uri, platform.clone(), opts.clone());
            let st = pw.wait(Duration::from_secs_f64(wait));
            if st != PrewarmState::Opening && st != PrewarmState::Loading {
                println!(
                    "{:7.3}  prewarm {st:?}, {} loaded{}",
                    t0.elapsed().as_secs_f64(),
                    pw.loaded(),
                    pw.error().map(|e| format!(": {e}")).unwrap_or_default()
                );
            }
            let rest = Duration::from_secs_f64(wait).saturating_sub(t0.elapsed());
            std::thread::sleep(rest);
            println!(
                "{:7.3}  > play (prewarm {:?})",
                t0.elapsed().as_secs_f64(),
                pw.state()
            );
            let pressed = Instant::now();
            (
                Player::open_prepared(pw, platform.clone(), log, opts),
                pressed,
            )
        }
        None => (
            Player::open(&uri, platform.clone(), log, opts),
            Instant::now(),
        ),
    };
    let mut next = 0;
    let mut last_print = 0.0;
    let mut paused_until: Option<Instant> = None;
    while pressed.elapsed().as_secs_f64() < secs {
        let now = pressed.elapsed().as_secs_f64();
        if let Some(u) = paused_until {
            if Instant::now() >= u {
                player.play();
                paused_until = None;
                println!("{now:7.3}  > play");
            }
        }
        while next < plan.len() && plan[next].0 <= now {
            match plan[next].1 {
                Act::Seek(to) => {
                    println!("{now:7.3}  > seek {to}");
                    player.seek(to, SeekMode::Exact);
                }
                Act::Pause(d) => {
                    println!("{now:7.3}  > pause {:.1}s", d.as_secs_f64());
                    player.pause();
                    paused_until = Some(Instant::now() + d);
                }
                Act::Audio(t) => {
                    println!("{now:7.3}  > audio track {t}");
                    player.select_audio(t);
                }
                Act::Subs(t) => {
                    println!("{now:7.3}  > subtitle track {t}");
                    player.select_subtitle(Some(t));
                }
                Act::Scrub(to) => {
                    println!("{now:7.3}  > scrub {to}");
                    player.scrub(to);
                }
                Act::Commit(to) => {
                    println!("{now:7.3}  > let go at {to}");
                    player.commit_scrub(to, SeekMode::Exact);
                }
            }
            next += 1;
        }
        if now - last_print >= 2.0 {
            last_print = now;
            let s = player.snapshot();
            println!(
                "{now:7.3}  pos {} buf {} ({:.1} MB) {:?} shown {} dropped {} skipped {} net {:.1} MB/s drift {:+.1} ms",
                s.position,
                s.buffered,
                s.stats.buffer_bytes as f64 / 1e6,
                s.phase.unwrap(),
                s.stats.frames_shown,
                s.stats.frames_dropped,
                s.stats.frames_skipped,
                s.stats.network_rate as f64 / 1e6,
                s.stats.audio_drift_ms
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let snap = player.snapshot();
    drop(player);
    let ff = *first_frame.lock().unwrap();
    report(&world.lock().unwrap(), &snap);
    match ff {
        Some(at) => println!(
            "press Play to first picture: {:.1} ms ({})",
            at.duration_since(pressed).as_secs_f64() * 1000.0,
            if snap.stats.prewarmed {
                "prewarmed"
            } else {
                "cold open"
            }
        ),
        None => println!("press Play to first picture: never"),
    }
    let s = &snap.stats;
    if s.scrub_frames > 0 {
        println!(
            "scrub: {} previews shown, latency avg {:.1} ms, last {} ms, max {} ms, {:.0} KB each",
            s.scrub_frames,
            s.avg_scrub_ms,
            s.last_scrub_ms,
            s.max_scrub_ms,
            s.scrub_bytes as f64 / s.scrub_frames as f64 / 1024.0
        );
    }
    Ok(())
}

/// Media time heard at `ns`, from the simulated speaker's record.
fn heard_at(heard: &[(i64, Us)], ns: i64) -> Option<Us> {
    let i = heard.partition_point(|h| h.0 <= ns);
    if i == 0 || i >= heard.len() {
        return None;
    }
    let (a, b) = (heard[i - 1], heard[i]);
    if b.0 - a.0 > 50_000_000 || b.1 < a.1 {
        return None; // a gap (pause, seek): no truth here
    }
    let f = (ns - a.0) as f64 / (b.0 - a.0).max(1) as f64;
    Some(Us(a.1 .0 + ((b.1 .0 - a.1 .0) as f64 * f) as i64))
}

fn report(w: &coreplayer::sim::World, s: &coreplayer::engine::Snapshot) {
    let mut errs: Vec<f64> = w
        .shown
        .iter()
        .filter_map(|(pts, at)| heard_at(&w.heard, *at).map(|h| (*pts - h).0 as f64 / 1000.0))
        .collect();
    let mut gaps = Vec::new();
    for p in w.shown.windows(2) {
        let dp = (p[1].0 - p[0].0).0;
        let dt = p[1].1 - p[0].1;
        if dp > 0 && dp < 100_000 && dt < 200_000_000 {
            gaps.push((dt as f64 / 1e6) - dp as f64 / 1000.0);
        }
    }
    println!("\n== report");
    println!(
        "startup {} ms, last seek {} ms, stalls {}",
        s.stats.startup_ms, s.stats.last_seek_ms, s.stats.video_stalls
    );
    println!(
        "frames shown {} dropped {} skipped {}  (sim saw {} shown, {} dropped, {} flushes)",
        s.stats.frames_shown,
        s.stats.frames_dropped,
        s.stats.frames_skipped,
        w.shown.len(),
        w.dropped,
        w.decoder_flushes
    );
    if !errs.is_empty() {
        errs.sort_by(|a, b| a.abs().partial_cmp(&b.abs()).unwrap());
        let mean = errs.iter().sum::<f64>() / errs.len() as f64;
        let p95 = errs[errs.len() * 95 / 100].abs();
        let max = errs.last().unwrap().abs();
        println!(
            "A/V sync over {} frames: mean {mean:+.2} ms, p95 |{p95:.2}| ms, max |{max:.2}| ms",
            errs.len()
        );
    } else {
        println!("A/V sync: no overlap with audio");
    }
    if !gaps.is_empty() {
        let bad = gaps.iter().filter(|g| g.abs() > 4.0).count();
        let worst = gaps.iter().map(|g| g.abs()).fold(0.0, f64::max);
        println!(
            "pacing over {} intervals: {} off by more than 4 ms, worst {worst:.2} ms",
            gaps.len(),
            bad
        );
    }
    for e in &w.errors {
        println!("sim error: {e}");
    }
}
