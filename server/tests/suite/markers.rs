//! Intros and credits found by listening: synthetic episodes share a title tune at different
//! points and an end tune, a film ends on rolling credits. Skipped when ffmpeg can't
//! fingerprint sound.

use crate::util::{start_server, Library};
use server::library::folder::path_id;
use server::library::{markers, Edition, Heard};
use server::Config;
use std::f64::consts::TAU;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const RATE: u32 = 22_050;

/// `secs` of a tune of quarter-second notes that never repeats (chromaprint hears it as music).
fn tune(seed: u32, secs: f64) -> impl Iterator<Item = i16> {
    // A note from a hash of the note's number: no loop for the matcher to slip along.
    let note = |t: f64, rate: f64, salt: u32| {
        let hash = ((t * rate).floor() * 12.9898 + f64::from(salt)).sin() * 43_758.545_3;
        ((hash.fract().abs() * 12.0).floor() / 12.0).exp2()
    };
    (0..(secs * f64::from(RATE)) as u32).map(move |n| {
        let t = f64::from(n) / f64::from(RATE);
        let sound = 0.3 * (TAU * t * 220.0 * note(t, 4.0, seed * 7 + 1)).sin()
            + 0.2 * (TAU * t * 330.0 * note(t, 3.0, seed * 13 + 5)).sin();
        (sound * 32_767.0) as i16
    })
}

/// Writes an `len` s clip: tunes of its own, then each `(at, secs, tune)`; gray pictures, black from
/// `black_from` s on.
fn clip(to: &Path, len: f64, tunes: &[(f64, f64, u32)], seed: u32, black_from: Option<f64>) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let mut sound: Vec<u8> = Vec::new();
    let mut add = |which, secs| sound.extend(tune(which, secs).flat_map(i16::to_le_bytes));
    let mut t = 0.0;
    for (own, &(at, secs, which)) in (11 + seed * 10..).zip(tunes) {
        add(own, at - t);
        add(which, secs);
        t = at + secs;
    }
    add(11 + seed * 10 + tunes.len() as u32, len - t);
    let black = black_from.unwrap_or(len);
    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "s16le", "-ar", &RATE.to_string(), "-i", "pipe:0"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!(
            "color=c=gray:s=64x36:r=5:d={len},drawbox=c=black:t=fill:enable='gte(t,{black})'"
        ))
        .args(["-c:v", "mpeg4", "-c:a", "flac", "-t", &len.to_string()])
        .arg(to)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    ffmpeg.stdin.take().unwrap().write_all(&sound).unwrap();
    assert!(ffmpeg.wait().unwrap().success(), "made {}", to.display());
}

fn near(got: f64, want: f64, tol: f64) -> bool {
    (got - want).abs() <= tol
}

#[test]
fn episodes_get_markers_while_films_and_chaptered_episodes_are_skipped() {
    let _ffmpeg = crate::util::uses_ffmpeg();
    if !server::ffmpeg::available() || !markers::chromaprint_available() {
        eprintln!("no ffmpeg with chromaprint: skipped");
        return;
    }
    let lib = Library::new();
    let season = "TV Shows/Show/Season 01";
    // (where the title tune starts, the episode's length): 30 s tune, 25 s end tune
    // 6 s before the end.
    let eps = [(4.0, 120.0), (17.0, 126.0), (0.0, 118.0)];
    // A lone episode with rolling black credits: detected via keyframe-only video cues.
    let lone = "TV Shows/Mini/Season 01/Mini - S01E01.mkv";
    // A film with rolling black credits: movies are NEVER video-scanned by markers.
    let film = "Movies/A Film (2020)/A Film (2020).mkv";
    // A chaptered episode whose mediainfo already carries Intro + End Credits: skipped completely.
    let chap_rel = "TV Shows/Chaptered/Season 01/Chaptered - S01E01.mkv";
    let chap_path = lib.root.join(chap_rel);
    for (k, &(at, len)) in eps.iter().enumerate() {
        let to = format!("{season}/Show - S01E0{}.mkv", k + 1);
        let tunes = [(at, 30.0, 1), (len - 31.0, 25.0, 2)];
        clip(&lib.root.join(to), len, &tunes, k as u32 + 1, None);
    }
    clip(&lib.root.join(lone), 80.0, &[], 8, Some(52.0));
    clip(&lib.root.join(film), 80.0, &[], 9, Some(52.0));
    clip(&chap_path, 60.0, &[], 7, Some(40.0));
    let chap_meta = std::fs::metadata(&chap_path).unwrap();
    let chap_mtime = chap_meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = lib.dir.join("state");
    let mi = format!(
        r#"{{"{}":{{"size":{},"mtime":{chap_mtime},"v":{},"info":{{"dur":60,"chapters":[{{"start":5,"end":35,"title":"Intro"}},{{"start":35,"end":50}},{{"start":50,"end":60,"title":"End Credits"}}]}}}}}}"#,
        chap_path.display(),
        chap_meta.len(),
        server::library::media_info::MI_VERSION
    );
    crate::util::touch(&state, "mediainfo.json", mi.as_bytes());

    let mut cfg = Config::new(&lib.root);
    cfg.state = Some(state.clone());
    let core = start_server(cfg);
    let app = core.app();

    let heard = |rel: &str| -> Option<Heard> {
        let videos = app.library.local_videos().unwrap();
        videos.into_iter().find(|v| v.rel == rel).unwrap().heard
    };
    let edition = |rel: &str| -> Edition {
        let found = app.library.by_app_id(&path_id(rel)).unwrap().unwrap();
        found.edition.unwrap()
    };
    // Busy: immediately yields with more=true and caches nothing.
    let busy_pass = app.detect_markers(&|| true, Duration::from_secs(600));
    assert_eq!(busy_pass.done, 0);
    assert!(busy_pass.more);
    assert_eq!(heard(lone), None);

    // Idle: processes the 3 season episodes + the 1 lone episode (4 total); skips the movie and chaptered episode.
    let pass = app.detect_markers(&|| false, Duration::from_secs(600));
    assert_eq!(pass.done, 4);
    assert!(!pass.more);

    for (k, &(at, len)) in eps.iter().enumerate() {
        let it = edition(&format!("{season}/Show - S01E0{}.mkv", k + 1));
        let (a, b) = it
            .intro
            .unwrap_or_else(|| panic!("episode {}: no intro", k + 1));
        assert!(
            near(a, at, 1.0),
            "episode {}: intro from {a}, not {at}",
            k + 1
        );
        assert!(near(b, at + 30.0, 2.5), "episode {}: intro to {b}", k + 1);
        let (a, b) = it
            .credits
            .unwrap_or_else(|| panic!("episode {}: no credits", k + 1));
        assert!(
            near(a, len - 31.0, 1.0),
            "episode {}: credits from {a}",
            k + 1
        );
        assert!(
            near(b, len, 0.5),
            "episode {}: credits to {b}, not {len}",
            k + 1
        );
    }
    let l = edition(lone);
    assert_eq!(l.intro, None);
    let (a, b) = l.credits.expect("lone episode rolling credits");
    assert!(
        near(a, 52.0, 2.5) && near(b, 80.0, 0.5),
        "lone episode credits {a}..{b}"
    );

    // Movie was never scanned.
    let f = edition(film);
    assert_eq!(f.intro, None);
    assert_eq!(f.credits, None);
    assert_eq!(heard(film), None);

    // Chaptered episode kept its chapters and was never listened to.
    let ch = edition(chap_rel);
    assert_eq!(ch.intro, Some((5.0, 35.0)));
    assert_eq!(ch.credits, Some((50.0, 60.0)));
    assert_eq!(heard(chap_rel), None);

    // Kept: the next pass listens to nothing, and reading the folder again changes nothing.
    assert!(heard(lone).is_some());
    let again = app.detect_markers(&|| false, Duration::from_secs(600));
    assert_eq!(again.done, 0);
    app.refresh(true);
    assert_eq!(edition(lone).credits, l.credits);

    // A new episode: it is listened to, and the others compared with it once more.
    let rel = format!("{season}/Show - S01E04.mkv");
    clip(
        &lib.root.join(&rel),
        122.0,
        &[(9.0, 30.0, 1), (91.0, 25.0, 2)],
        4,
        None,
    );
    app.refresh(true);
    let more = app.detect_markers(&|| false, Duration::from_secs(600));
    assert!(more.done >= 1);
    let (a, _) = edition(&rel).intro.expect("new intro");
    assert!(near(a, 9.0, 1.0), "new episode's intro from {a}");
}
