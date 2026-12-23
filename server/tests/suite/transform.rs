//! Tracks the server changes as it sends them (`ClientMsg::Transform`): Dolby Vision 7 as 8.1,
//! and sound the device can't play decoded to PCM by an ffmpeg child. Packets as they arrive,
//! seeks, track switches, reconnects and head start, and that every ffmpeg child is gone after.
//!
//! The sound tests need ffmpeg; without it they say so and pass.

use crate::common;
use crate::util;

use common::*;
use playback::decoding::audio::encoding;
use playback::player::{HeadStart, Options, Phase};
use playback::sim::SimConfig;
use playback::source::ProtocolDemuxer;
use shared::bytes::HttpOptions;
use shared::codec::dovi::{convert_rpu, P7ToP81, NAL_RPU};
use shared::codec::{nal::hevc_type, Transform};
use shared::container::{self, Demuxer};
use shared::media::{Codec, Kind, Packet};
use shared::{Error, Us};
use std::time::{Duration, Instant};
use util::*;

const DV: &str = "Movies/Dolby (2024)/Dolby (2024).mkv";

/// Whether ffmpeg is here; while the guard lives, no other ffmpeg test runs.
fn ffmpeg() -> Option<std::sync::MutexGuard<'static, ()>> {
    let ok = server::playing::audio_decode::available();
    if !ok {
        eprintln!("no ffmpeg here: skipped");
        return None;
    }
    Some(util::ffmpeg_lock())
}

/// ffmpeg processes this test process started (the server runs inside it), zombies included.
fn ffmpeg_children() -> Vec<(u32, char)> {
    let me = std::process::id();
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // pid (comm) state ppid ...
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let comm = &stat[stat.find('(').unwrap() + 1..close];
        let rest: Vec<&str> = stat[close + 2..].split(' ').collect();
        let (state, ppid) = (
            rest[0].chars().next().unwrap(),
            rest[1].parse::<u32>().unwrap(),
        );
        if ppid == me && comm == "ffmpeg" {
            out.push((pid, state));
        }
    }
    out
}

/// Waits until no ffmpeg child is left (killed and reaped), failing after a while.
fn no_ffmpeg_left(what: &str) {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let left = ffmpeg_children();
        if left.is_empty() {
            return;
        }
        assert!(
            Instant::now() < until,
            "{what}: ffmpeg left behind {left:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn open(srv: &server::Handle, path: &str) -> ProtocolDemuxer {
    ProtocolDemuxer::open(&srv.url(path), HttpOptions::default()).unwrap()
}

/// Every packet up to the end.
fn read_all(d: &mut dyn Demuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    loop {
        match d.read() {
            Ok(p) => out.push(p),
            Err(Error::Eof) => return out,
            Err(e) => panic!("{e}"),
        }
    }
}

/// Reads until `n` packets of `track` came (or the end).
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

fn local(file: &str) -> Box<dyn Demuxer> {
    container::open(streaming::open(data(file).to_str().unwrap(), HttpOptions::default()).unwrap())
        .unwrap()
}

/// PCM packets of one track: back to back, whole stereo frames, each as long as its bytes.
fn assert_continuous(ps: &[Packet], rate: i64, frame: usize) {
    for p in ps {
        assert_eq!(p.data.len() % frame, 0);
        let frames = (p.data.len() / frame) as i64;
        let dur = p.duration.unwrap().0;
        assert!(
            (dur - frames * 1_000_000 / rate).abs() <= 1,
            "{dur} for {frames}"
        );
    }
    for w in ps.windows(2) {
        assert_eq!(
            w[0].pts + w[0].duration.unwrap(),
            w[1].pts,
            "a gap in the sound"
        );
    }
}

#[test]
#[ignore = "slow soak"]
fn the_manifest_lists_what_the_server_can_change() {
    let lib = Library::new();
    lib.add("dv-p7.mkv", DV);
    let srv = lib.serve();
    let d = open(&srv, DV);
    assert!(d.can_transform(Transform::DoviP81));
    assert_eq!(
        d.can_transform(Transform::AudioPcm),
        server::playing::audio_decode::available()
    );
    // A track that can't be changed so is refused here, before anything is asked.
    let mut d = d;
    assert!(d.transform(1, Transform::DoviP81).is_err());
    assert!(d.transform(9, Transform::AudioPcm).is_err());
}

#[test]
#[ignore = "slow soak"]
fn dolby_vision_7_arrives_as_8_1() {
    let lib = Library::new();
    lib.add("dv-p7.mkv", DV);
    let srv = lib.serve();
    let mut d = open(&srv, DV);
    d.transform(0, Transform::DoviP81).unwrap();
    let dv = d
        .info()
        .track(0)
        .unwrap()
        .video
        .clone()
        .unwrap()
        .dovi
        .unwrap();
    assert_eq!((dv.profile, dv.bl_compat_id, dv.el), (8, 1, false));
    d.select(&[0]);
    let got = read_all(&mut d);
    assert_eq!(got.len(), 40);

    // The very bytes the player's own filter makes of the file.
    let mut file = local("dv-p7.mkv");
    file.select(&[0]);
    let mut f = P7ToP81::new(4);
    let mut want = read_all(file.as_mut());
    for p in &mut want {
        f.convert(&mut p.data);
    }
    assert_eq!(f.converted, 40);
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        assert_eq!((g.pts, &g.data), (w.pts, &w.data));
        // No enhancement layer left, and every RPU is 8.1 already.
        let nals = shared::codec::nal::split_length_prefixed(&g.data, 4).unwrap();
        for (s, e) in nals {
            let unit = &g.data[s..e];
            assert_ne!(hevc_type(unit[0]), 63, "the second layer is gone");
            if hevc_type(unit[0]) == NAL_RPU {
                assert_eq!(convert_rpu(unit, &mut None).unwrap(), None);
            }
        }
    }
    let st = srv.stats();
    assert_eq!(
        (st.transforms, st.dovi_rpus, st.dovi_el_dropped),
        (1, 40, 40)
    );
}

#[test]
#[ignore = "slow soak"]
fn a_profile_8_tv_plays_profile_7_as_8_1_from_the_server_and_from_a_file() {
    let lib = Library::new();
    lib.add("dv-p7.mkv", DV);
    let srv = lib.serve();
    // A TV whose Dolby Vision decoder takes profile 8 (0x100) only.
    let tv = || SimConfig {
        dolby_vision_profiles: vec![0x100],
        ..SimConfig::default()
    };
    let video_codec = |r: &Run| {
        let o = r.opened();
        o.tracks
            .iter()
            .find(|t| t.kind == Kind::Video)
            .unwrap()
            .codec
            .clone()
    };
    // Over core://: the server converts, the player decodes 8.1 as it comes.
    let mut r = start_on(&srv.url(DV), Options::default(), tv());
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(video_codec(&r), "Dolby Vision 8.1");
    r.wait(5.0, "pictures", |r| r.shown_from(Us::ZERO) >= 10);
    assert!(srv.stats().dovi_rpus > 0);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
    // A file: the player converts it itself.
    let mut r = start_on(
        data("dv-p7.mkv").to_str().unwrap(),
        Options::default(),
        tv(),
    );
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(video_codec(&r), "Dolby Vision 8.1 (from 7)");
    r.wait(5.0, "pictures", |r| r.shown_from(Us::ZERO) >= 10);
    r.close();
    // A TV that takes profile 7 gets it unchanged: nothing asked of the server.
    let before = srv.stats().transforms;
    let mut r = start(&srv.url(DV), Options::default());
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(video_codec(&r), "Dolby Vision 7");
    r.close();
    assert_eq!(srv.stats().transforms, before);
}

#[test]
#[ignore = "slow soak"]
fn sound_arrives_as_pcm_in_step_with_the_film() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let mut d = open(&srv, FILM);
    d.transform(1, Transform::AudioPcm).unwrap();
    let t = d.info().track(1).unwrap().clone();
    assert!(matches!(
        t.codec,
        Codec::Pcm {
            bits: 16,
            big_endian: false,
            float: false,
            ..
        }
    ));
    let a = t.audio.unwrap();
    assert_eq!((a.sample_rate, a.channels, a.bits), (48_000, 2, 16));
    d.select(&[0, 1]);
    let all = read_all(&mut d);
    let pcm: Vec<Packet> = all.iter().filter(|p| p.track == 1).cloned().collect();
    assert_continuous(&pcm, 48_000, 4);

    // It starts where the compressed sound does, and lasts as long.
    let mut file = local("clip.mkv");
    file.select(&[1]);
    let ac3 = read_all(file.as_mut());
    assert_eq!(pcm[0].pts, ac3[0].pts);
    let ac3_end = ac3.last().map(|p| p.pts + Us::from_ms(32)).unwrap();
    let pcm_end = pcm.last().map(|p| p.pts + p.duration.unwrap()).unwrap();
    assert!(
        (pcm_end - ac3_end).0.abs() <= 1_000,
        "PCM ends at {pcm_end}, the sound at {ac3_end}"
    );
    // The pictures are untouched, and it isn't silence.
    assert_eq!(all.iter().filter(|p| p.track == 0).count(), {
        let mut v = local("clip.mkv");
        v.select(&[0]);
        read_all(v.as_mut()).len()
    });
    assert!(pcm.iter().any(|p| p.data.iter().any(|&b| b != 0)));
    let st = srv.stats();
    assert_eq!(st.pcm_decoders, 1);
    assert_eq!(st.pcm_packets as usize, pcm.len());
    drop(d);
    no_ffmpeg_left("after the end");
}

#[test]
#[ignore = "slow soak"]
fn seeks_and_track_switches_start_new_decoders_and_reap_the_old() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut d = open(&srv, FILM);
    d.transform(1, Transform::AudioPcm).unwrap();
    d.transform(2, Transform::AudioPcm).unwrap();
    d.select(&[0, 1]);
    for (i, to) in [5_000, 12_000, 3_000].into_iter().enumerate() {
        let kf = d.seek(Us::from_ms(to)).unwrap();
        let pcm = read_track(&mut d, 1, 20);
        assert_eq!(pcm.len(), 20, "seek {i}");
        assert_continuous(&pcm, 48_000, 4);
        // From the first sound packet after the keyframe on, not from the start.
        assert!(
            pcm[0].pts >= kf - Us::from_ms(100),
            "{} before {kf}",
            pcm[0].pts
        );
        assert!(
            pcm[0].pts <= kf + Us::from_ms(100),
            "{} after {kf}",
            pcm[0].pts
        );
        // One child at a time: the one before the seek is gone (and reaped).
        let kids = ffmpeg_children();
        assert!(kids.len() <= 1, "{kids:?}");
        assert!(kids.iter().all(|&(_, s)| s != 'Z'), "zombie: {kids:?}");
    }
    // Switching to the other sound track: its own decoder, the old one stops.
    d.select(&[0, 2]);
    d.seek(Us::from_ms(8_000)).unwrap();
    let pcm = read_track(&mut d, 2, 20);
    assert_eq!(pcm.len(), 20);
    assert_continuous(&pcm, 48_000, 4);
    assert!(ffmpeg_children().len() <= 1);
    assert_eq!(srv.stats().pcm_decoders, 4);
    // Leaving mid-stream: the server lets go of everything.
    drop(d);
    no_ffmpeg_left("after the player left");
    let until = Instant::now() + Duration::from_secs(5);
    while srv.open_connections() > 0 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A TV that can neither decode nor pass on the file's DD.
fn no_dolby() -> SimConfig {
    SimConfig {
        unsupported: vec!["audio/ac3"],
        passthrough: Vec::new(),
        ..SimConfig::default()
    }
}

#[test]
#[ignore = "slow soak"]
fn a_tv_without_the_sounds_decoder_plays_it_as_pcm() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    let mut r = start_on(&srv.url(FILM), Options::default(), no_dolby());
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    let o = r.opened();
    let dd = o.tracks.iter().find(|t| t.id == 1).unwrap();
    assert!(dd.playable, "{dd:?}");
    assert_eq!(dd.codec, "PCM stereo");
    // AAC plays as it is: only the track that needed it was changed.
    let aac = o.tracks.iter().find(|t| t.id == 2).unwrap();
    assert_eq!(aac.codec, "AAC stereo");
    assert_eq!(srv.stats().transforms, 1);
    r.wait(5.0, "sound heard", |r| r.last_heard() > Us::from_secs(1));
    assert!(r.world.lock().unwrap().outputs.contains(&encoding::PCM_16));
    // Seek, switch to AAC and back: the sound comes each time.
    r.p()
        .seek(Us::from_secs(10), playback::player::SeekMode::Exact);
    r.wait(5.0, "heard after the seek", |r| {
        r.last_heard() > Us::from_secs(11)
    });
    r.p().select_audio(2);
    r.wait(5.0, "AAC heard", |r| r.last_heard() > Us::from_secs(12));
    r.p().select_audio(1);
    r.wait(5.0, "DD as PCM heard again", |r| {
        r.last_heard() > Us::from_secs(13)
    });
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
    drop(srv);
    no_ffmpeg_left("after playing");
}

#[test]
#[ignore = "slow soak"]
fn a_reconnect_asks_for_the_changes_again() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    // The first connections are cut a little way in, each at another point, so the cut
    // comes after a decoded sound packet one time and after a picture another.
    let px = proxy(srv.addr(), |n| Leg {
        cut: [400_000, 250_000, 330_000].get(n).copied(),
        ..Leg::default()
    });
    let mut r = start_on(&px.url(&srv, FILM), Options::default(), no_dolby());
    r.wait(20.0, "sound well past the cuts", |r| {
        r.last_heard() > Us::from_secs(12)
    });
    assert!(px.connections.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    let st = srv.stats();
    // Asked on both connections, and decoded on both.
    assert!(st.transforms >= 2, "{st:?}");
    assert!(st.pcm_decoders >= 2, "{st:?}");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    assert_unbroken(&r.world.lock().unwrap());
    r.close();
    no_ffmpeg_left("after the reconnect");
}

/// Through the reconnects: no picture shown twice or out of order, and the sound heard
/// never jumps back (sound again) or ahead of the clock (sound lost).
fn assert_unbroken(w: &playback::sim::World) {
    let pts: Vec<Us> = w.shown.iter().map(|s| s.0).collect();
    assert!(
        pts.windows(2).all(|p| p[0] < p[1]),
        "pictures repeated or out of order: {:?}",
        pts.windows(2).find(|p| p[0] >= p[1])
    );
    for h in w.heard.windows(2) {
        let wall = Us((h[1].0 - h[0].0) / 1000);
        let heard = h[1].1 - h[0].1;
        assert!(heard >= Us::from_ms(-5), "sound went back: {h:?}");
        assert!(
            heard <= wall + Us::from_ms(100),
            "sound jumped {heard} in {wall}: {h:?}"
        );
    }
}

#[test]
#[ignore = "slow soak"]
fn a_session_with_a_head_start_keeps_its_changes() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    lib.add("clip.mkv", FILM);
    let srv = lib.serve();
    let dev = std::sync::Arc::new(playback::sim::SimPlatform::new(no_dolby()));
    let pw = HeadStart::begin(&srv.url(FILM), dev.clone(), Options::default());
    pw.wait(Duration::from_secs(5));
    let mut r = start_prepared(pw, dev, Options::default());
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    assert_eq!(
        r.opened().tracks.iter().find(|t| t.id == 1).unwrap().codec,
        "PCM stereo"
    );
    r.wait(5.0, "sound heard", |r| r.last_heard() > Us::from_secs(1));
    // One connection, one request to change the track.
    assert_eq!(srv.stats().transforms, 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
    no_ffmpeg_left("after the prewarmed session");
}

/// `clip.mkv`'s picture with 5.1 DD made from its sound, at `rel` in the library; false (and a
/// note) without ffmpeg.
fn surround_film(lib: &Library, rel: &str) -> bool {
    let to = lib.root.join(rel);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let made = std::process::Command::new(server::playing::audio_decode::ffmpeg())
        .args(["-v", "error", "-y", "-i"])
        .arg(data("clip.mkv"))
        .args([
            "-map", "0:v:0", "-map", "0:a:0", "-c:v", "copy", "-c:a", "ac3", "-ac", "6", "-b:a",
            "384k",
        ])
        .arg(&to)
        .stdin(std::process::Stdio::null())
        .status();
    made.is_ok_and(|s| s.success())
}

/// A device whose output plays stereo gets 5.1 the server decodes mixed down there: a third
/// of the bytes, in the shape it plays. One that takes 5.1 (or an older app that doesn't say)
/// gets all six channels, as before.
#[test]
fn surround_is_mixed_down_on_the_server_for_a_stereo_output() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    if !surround_film(&lib, FILM) {
        eprintln!("couldn't make a 5.1 clip: skipped");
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
    let stereo = srv.stats().by_track.get(&1).copied().unwrap_or_default();
    assert_eq!(sound(8), (6, true));
    assert_eq!(sound(6), (6, true));
    // Over the wire too: a stereo second is 192 kB, a 5.1 one three times that.
    let mut d = open(&srv, FILM);
    d.transform(1, Transform::AudioPcmMax(2)).unwrap();
    assert_eq!(
        d.info().track(1).unwrap().audio.as_ref().unwrap().channels,
        2
    );
    d.select(&[1]);
    d.seek(Us::from_secs(2)).unwrap();
    let pcm = read_track(&mut d, 1, 20);
    assert_continuous(&pcm, 48_000, 4);
    drop(d);
    let mut d = open(&srv, FILM);
    d.transform(1, Transform::AudioPcm).unwrap();
    d.select(&[1]);
    d.seek(Us::from_secs(2)).unwrap();
    let pcm = read_track(&mut d, 1, 20);
    assert_continuous(&pcm, 48_000, 12);
    drop(d);
    assert!(stereo.1 > 0);
    no_ffmpeg_left("after playing");
}

/// The worst gap between two pictures shown one after the other from `from` to `to`, by
/// screen time; and whether their times only ever went forward.
fn pacing(w: &playback::sim::World, from: Us, to: Us) -> (Duration, bool) {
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

/// Switching to sound the server decodes keeps the picture playing too: the new decoder starts
/// at the re-read's first packet, and its sound joins the clock.
#[test]
fn switching_to_server_decoded_sound_keeps_the_picture() {
    let Some(_one_at_a_time) = ffmpeg() else {
        return;
    };
    let lib = Library::new();
    lib.add("dual.mkv", FILM);
    let srv = lib.serve();
    // DD can't play here: the server decodes it; AAC plays as it is. Start on AAC.
    let opts = Options {
        prefs: playback::player::Prefs {
            audio_languages: vec!["fr".into()],
            ..Default::default()
        },
        ..Options::default()
    };
    let mut r = start_on(&srv.url(FILM), opts, no_dolby());
    r.wait(5.0, "playing", |r| r.phase() == Some(Phase::Ready));
    r.wait(6.0, "2 s in", |r| r.last_heard() > Us::from_secs(2));
    let flushes = r.world.lock().unwrap().decoder_flushes;
    let audio = r.opened().audio;
    let other = if audio == Some(1) { 2 } else { 1 };
    let at = r.p().snapshot().position;
    r.p().select_audio(other);
    r.wait(6.0, "3 s more", |r| r.last_heard() > at + Us::from_secs(3));
    let s = r.p().snapshot();
    assert_eq!(s.stats.seamless_audio_switches, 1);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    {
        let w = r.world.lock().unwrap();
        assert_eq!(
            w.decoder_flushes, flushes,
            "the picture's decoder was flushed"
        );
        // (Sync is measured with sound the device decodes, in `stream.rs`: the simulated
        // decoder times raw PCM by its own frame size, not the packets'.)
        let (gap, forward) = pacing(&w, at - Us::from_secs(1), at + Us::from_secs(2));
        assert!(gap < Duration::from_millis(100), "picture held {gap:?}");
        assert!(forward, "a picture shown again");
    }
    r.close();
    drop(srv);
    no_ffmpeg_left("after playing");
}
