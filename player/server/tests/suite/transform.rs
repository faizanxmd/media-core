//! Server-side audio PCM decode and downmix over `core://`.

use crate::common::*;
use crate::util::*;
use coreplayer::codec::Transform;
use coreplayer::container::Demuxer;
use coreplayer::engine::{Options, Phase};
use coreplayer::io::HttpOptions;
use coreplayer::media::{Kind, Packet};
use coreplayer::sim::SimConfig;
use coreplayer::stream::CoreStreamDemuxer;
use coreplayer::{Error, Us};
use std::time::{Duration, Instant};

fn ffmpeg() -> Option<std::sync::MutexGuard<'static, ()>> {
    if !core_engine::audio_decode::available() {
        return None;
    }
    Some(ffmpeg_lock())
}

fn no_ffmpeg_left(what: &str) {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return;
    };
    drop(rd);
    let me = std::process::id();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let mut left = Vec::new();
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(close) = stat.rfind(')') else {
                continue;
            };
            let comm = &stat[stat.find('(').unwrap() + 1..close];
            let rest: Vec<&str> = stat[close + 2..].split(' ').collect();
            if rest[1].parse::<u32>().ok() == Some(me) && comm == "ffmpeg" {
                left.push(pid);
            }
        }
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < until, "{what}: ffmpeg left {left:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn no_dolby() -> SimConfig {
    SimConfig {
        unsupported: vec!["audio/ac3"],
        passthrough: Vec::new(),
        ..SimConfig::default()
    }
}

fn read_track(d: &mut dyn Demuxer, track: u32, n: usize) -> Vec<Packet> {
    let mut out = Vec::new();
    while out.len() < n {
        match d.read() {
            Ok(p) if p.track == track => out.push(p),
            Ok(_) => {}
            Err(Error::Eof) => break,
            Err(e) => panic!("{e}"),
        }
    }
    out
}

fn surround_film(lib: &Library, rel: &str) -> bool {
    let to = lib.root.join(rel);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::process::Command::new(core_engine::audio_decode::ffmpeg())
        .args(["-v", "error", "-y", "-i"])
        .arg(data("clip.mkv"))
        .args([
            "-map", "0:v:0", "-map", "0:a:0", "-c:v", "copy", "-c:a", "ac3", "-ac", "6", "-b:a",
            "384k",
        ])
        .arg(&to)
        .stdin(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn surround_is_mixed_down_on_the_server_for_a_stereo_output() {
    let Some(_one) = ffmpeg() else { return };
    let lib = Library::new();
    if !surround_film(&lib, FILM) {
        return;
    }
    let srv = lib.serve();
    let sound = |max_pcm_channels| {
        let cfg = SimConfig {
            max_pcm_channels,
            ..no_dolby()
        };
        let mut r = start_on(&srv.url(FILM), Options::default(), cfg);
        r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
        r.wait(5.0, "sound heard", |r| r.last_heard() > Us::from_secs(1));
        let t = r
            .opened()
            .tracks
            .into_iter()
            .find(|t| t.kind == Kind::Audio)
            .unwrap();
        assert!(r.errors().is_empty(), "{:?}", r.errors());
        r.close();
        (t.channels, t.playable)
    };
    assert_eq!(sound(2), (2, true));
    assert_eq!(sound(6), (6, true));
    let mut d = CoreStreamDemuxer::open(&srv.url(FILM), HttpOptions::default()).unwrap();
    d.transform(1, Transform::AudioPcmMax(2)).unwrap();
    d.select(&[1]);
    d.seek(Us::from_secs(2)).unwrap();
    let pcm = read_track(&mut d, 1, 10);
    assert!(pcm.iter().all(|p| p.data.len() % 4 == 0));
    drop(d);
    no_ffmpeg_left("after playing");
}

#[test]
fn switching_to_server_decoded_sound_keeps_the_picture() {
    let Some(_one) = ffmpeg() else { return };
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let opts = Options {
        prefs: coreplayer::engine::Prefs {
            audio_languages: vec!["fr".into()],
            ..Default::default()
        },
        ..Options::default()
    };
    let mut r = start_on(&srv.url(FILM), opts, no_dolby());
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    r.wait(6.0, "2 s in", |r| r.last_heard() > Us::from_secs(2));
    let flushes = r.world.lock().unwrap().decoder_flushes;
    let other = if r.opened().audio == Some(1) { 2 } else { 1 };
    let at = r.p().snapshot().position;
    r.p().select_audio(other);
    r.wait(6.0, "3 s more", |r| r.last_heard() > at + Us::from_secs(3));
    assert_eq!(r.p().snapshot().stats.seamless_audio_switches, 1);
    assert_eq!(r.world.lock().unwrap().decoder_flushes, flushes);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
    drop(srv);
    no_ffmpeg_left("after playing");
}
