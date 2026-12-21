//! Core Player against a real core-engine server on localhost, over `core://`.

use crate::common::*;
use crate::util::*;
use coreplayer::container::Demuxer;
use coreplayer::engine::{Options, Phase};
use coreplayer::io::HttpOptions;
use coreplayer::stream::CoreStreamDemuxer;
use coreplayer::Us;
use std::time::{Duration, Instant};

fn lean() -> Options {
    Options {
        buffer_ahead: Us::from_secs(2),
        history: Us::from_ms(500),
        start_after: Us::from_ms(300),
        resume_after: Us::from_ms(600),
        ..Options::default()
    }
}

fn every_packet(d: &mut dyn Demuxer) -> Vec<coreplayer::media::Packet> {
    let mut out = Vec::new();
    loop {
        match d.read() {
            Ok(p) => out.push(p),
            Err(coreplayer::Error::Eof) => return out,
            Err(e) => panic!("{e}"),
        }
    }
}

fn file_packets(film: &std::path::Path, tracks: &[u32], to: Us) -> Vec<coreplayer::media::Packet> {
    let mut f = coreplayer::container::open(
        coreplayer::io::open(film.to_str().unwrap(), HttpOptions::default()).unwrap(),
    )
    .unwrap();
    f.select(tracks);
    f.seek(to).unwrap();
    every_packet(f.as_mut())
}

fn pacing(w: &coreplayer::sim::World, from: Us, to: Us) -> (Duration, bool) {
    let shown: Vec<_> = w
        .shown
        .iter()
        .filter(|(p, _)| (from..to).contains(p))
        .copied()
        .collect();
    let gap = shown
        .windows(2)
        .map(|w| Duration::from_nanos((w[1].1 - w[0].1).max(0) as u64))
        .max()
        .unwrap_or_default();
    (gap, shown.windows(2).all(|w| w[1].0 > w[0].0))
}

#[test]
fn a_reconnect_to_a_swapped_file_fails() {
    let _one_at_a_time = ffmpeg_lock();
    let ffmpeg = std::env::var("CORE_ENGINE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let swapped = lib.root.join("swapped.mkv");
    let made = std::process::Command::new(&ffmpeg)
        .args(["-v", "error", "-y", "-i"])
        .arg(data("clip.mkv"))
        .args([
            "-map", "0:1", "-map", "0:0", "-map", "0:2", "-map", "0:3", "-c", "copy",
        ])
        .arg(&swapped)
        .stdin(std::process::Stdio::null())
        .status();
    if !made.is_ok_and(|s| s.success()) {
        return;
    }
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    d.seek(Us::from_secs(2)).unwrap();
    d.read().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    std::fs::rename(&swapped, lib.root.join(FILM)).unwrap();
    srv.drop_connections();
    let until = Instant::now() + Duration::from_secs(5);
    let e = loop {
        assert!(Instant::now() < until, "never reconnected");
        match d.seek(Us::from_secs(2)) {
            Err(e) if !e.is_transient() => break e,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(e.to_string().contains("the file changed"), "{e}");
}

#[test]
fn a_reread_sends_the_new_sound_alone_then_carries_on() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let film = lib.root.join(FILM);
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    assert!(d.can_reread());
    d.select(&[0, 1]);
    d.seek(Us::ZERO).unwrap();
    let mut after = 0u64;
    loop {
        let p = d.read().unwrap();
        after = after.max(p.pos);
        if p.track == 0 && p.pts >= Us::from_secs(9) {
            break;
        }
    }
    d.select(&[0, 2]);
    let kf = d.reread(Us::from_secs(4), &[2], after).unwrap();
    let got = every_packet(&mut d);
    let first_late = got.iter().position(|p| p.pos > after).unwrap();
    assert!(first_late > 0);
    assert!(got[..first_late]
        .iter()
        .all(|p| p.track == 2 && p.pos <= after));
    let want = file_packets(&film, &[0, 2], kf);
    for track in [0, 2] {
        let mine: Vec<_> = got.iter().filter(|p| p.track == track).collect();
        let file: Vec<_> = want
            .iter()
            .filter(|p| p.track == track && (track == 2 || p.pos > after))
            .collect();
        assert_eq!(mine, file);
    }
    assert_eq!(srv.stats().connections, 1);
}

#[test]
fn switching_sound_keeps_the_picture_playing() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(6.0, "3 s in", |r| r.last_heard() > Us::from_secs(3));
    let flushes = r.world.lock().unwrap().decoder_flushes;
    let at = r.p().snapshot().position;
    r.p().select_audio(2);
    r.wait(5.0, "French sound", |_| {
        srv.stats().by_track.get(&2).is_some_and(|t| t.0 > 40)
    });
    r.wait(6.0, "3 s more", |r| r.last_heard() > at + Us::from_secs(3));
    let s = r.p().snapshot();
    assert_eq!(s.stats.seamless_audio_switches, 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    let w = r.world.lock().unwrap();
    assert_eq!(w.decoder_flushes, flushes);
    let (gap, forward) = pacing(&w, at - Us::from_secs(1), at + Us::from_secs(2));
    assert!(gap < Duration::from_millis(100) && forward);
    let worst = worst_sync(&w, at + Us::from_ms(800), at + Us::from_secs(2)).unwrap();
    assert!(worst < Us::from_ms(45), "out of step by {worst}");
    drop(w);
    r.close();
}

#[test]
fn back_to_back_sound_switches_never_lose_pictures() {
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut r = start(&srv.url(FILM), lean());
    r.wait(5.0, "ready", |r| r.phase() == Some(Phase::Ready));
    r.wait(6.0, "2 s in", |r| r.last_heard() > Us::from_secs(2));
    r.p().select_audio(2);
    std::thread::sleep(Duration::from_millis(15));
    r.p().select_audio(1);
    std::thread::sleep(Duration::from_millis(15));
    r.p().select_audio(2);
    let at = r.p().snapshot().position;
    r.wait(8.0, "plays past rapid switches", |r| {
        r.last_heard() > at + Us::from_secs(3)
    });
    assert_eq!(r.phase(), Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}
