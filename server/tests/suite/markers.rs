//! Intros and credits found by listening: synthetic episodes share a title tune at different
//! points and an end tune, a film ends on rolling credits. Skipped when ffmpeg can't
//! fingerprint sound.

use crate::util::Library;
use server::library::folder::path_id;
use server::pictures::markers;
use server::{Config, Server};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// A tune of quarter-second notes that never repeats (chromaprint hears it as music).
fn tune(seed: u32) -> String {
    // A note from a hash of the note's number: no loop for the matcher to slip along.
    let note = |rate: u32, salt: u32| {
        format!("floor(12*abs(mod(sin(floor(t*{rate})*12.9898+{salt})*43758.5453,1)))")
    };
    format!(
        "0.3*sin(2*PI*t*220*pow(2,{}/12))+0.2*sin(2*PI*t*330*pow(2,{}/12))",
        note(4, seed * 7 + 1),
        note(3, seed * 13 + 5)
    )
}

/// Writes an `len` s clip: tunes of its own, then each `(at, secs, tune)`; gray pictures, black from
/// `black_from` s on.
fn clip(to: &Path, len: f64, tunes: &[(f64, f64, u32)], seed: u32, black_from: Option<f64>) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let mut inputs: Vec<String> = Vec::new();
    let mut t = 0.0;
    let mut k = 0;
    let mut filler = |d: f64, inputs: &mut Vec<String>| {
        if d > 0.0 {
            k += 1;
            inputs.push(format!(
                "aevalsrc='{}':d={d}:s=22050",
                tune(10 + seed * 10 + k)
            ));
        }
    };
    for &(at, secs, which) in tunes {
        filler(at - t, &mut inputs);
        inputs.push(format!("aevalsrc='{}':d={secs}:s=22050", tune(which)));
        t = at + secs;
    }
    filler(len - t, &mut inputs);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    for i in &inputs {
        cmd.args(["-f", "lavfi", "-i", i]);
    }
    let gray = black_from.unwrap_or(len);
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        &format!("color=c=gray:s=64x36:r=5:d={gray}"),
    ]);
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        &format!("color=c=black:s=64x36:r=5:d={}", len - gray),
    ]);
    let n = inputs.len();
    let filter = format!(
        "{}concat=n={n}:v=0:a=1[a];[{n}:v][{}:v]concat=n=2:v=1:a=0[v]",
        (0..n).map(|i| format!("[{i}:a]")).collect::<String>(),
        n + 1
    );
    let ok = cmd
        .args(["-filter_complex", &filter, "-map", "[v]", "-map", "[a]"])
        .args([
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-ac",
            "1",
            "-t",
            &len.to_string(),
        ])
        .arg(to)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success(), "made {}", to.display());
}

fn near(got: f64, want: f64, tol: f64) -> bool {
    (got - want).abs() <= tol
}

#[test]
fn episodes_get_markers_while_films_and_chaptered_episodes_are_skipped() {
    let _one_at_a_time = crate::util::ffmpeg_lock();
    if !server::playing::audio_decode::available() || !markers::chromaprint_available() {
        eprintln!("no ffmpeg with chromaprint: skipped");
        return;
    }
    let lib = Library::new();
    let season = "TV Shows/Show/Season 01";
    // (where the title tune starts, the episode's length): 30 s tune, 25 s end tune
    // 6 s before the end.
    let eps = [(4.0, 120.0), (17.0, 126.0), (0.0, 118.0)];
    for (k, &(at, len)) in eps.iter().enumerate() {
        let rel = format!("{season}/Show - S01E0{}.mkv", k + 1);
        let tunes = [(at, 30.0, 1), (len - 31.0, 25.0, 2)];
        clip(&lib.root.join(rel), len, &tunes, k as u32 + 1, None);
    }
    // A lone episode with rolling black credits: detected via keyframe-only video cues.
    let lone = "TV Shows/Mini/Season 01/Mini - S01E01.mkv";
    clip(&lib.root.join(lone), 80.0, &[], 8, Some(52.0));

    // A film with rolling black credits: movies are NEVER video-scanned by markers.
    let film = "Movies/A Film (2020)/A Film (2020).mkv";
    clip(&lib.root.join(film), 80.0, &[], 9, Some(52.0));

    // A chaptered episode whose mediainfo already carries Intro + End Credits: skipped completely.
    let chap_rel = "TV Shows/Chaptered/Season 01/Chaptered - S01E01.mkv";
    let chap_path = lib.root.join(chap_rel);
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
    let core = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let app = core.app();

    assert!(!state.join("markers.json").exists());
    let state = state.join("v2");
    // Busy: immediately yields with more=true and caches nothing.
    let busy_pass = app.detect_markers(&|| true, Duration::from_secs(600));
    assert_eq!(busy_pass.done, 0);
    assert!(busy_pass.more);
    assert!(markers::load(&state).is_empty());

    // Idle: processes the 3 season episodes + the 1 lone episode (4 total); skips the movie and chaptered episode.
    let pass = app.detect_markers(&|| false, Duration::from_secs(600));
    assert_eq!(pass.done, 4);
    assert!(!pass.more);

    let cat = app.catalog();
    for (k, &(at, len)) in eps.iter().enumerate() {
        let it = cat
            .get(&path_id(&format!("{season}/Show - S01E0{}.mkv", k + 1)))
            .unwrap();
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
    let l = cat.get(&path_id(lone)).unwrap();
    assert_eq!(l.intro, None);
    let (a, b) = l.credits.expect("lone episode rolling credits");
    assert!(
        near(a, 52.0, 2.5) && near(b, 80.0, 0.5),
        "lone episode credits {a}..{b}"
    );

    // Movie was never scanned.
    let f = cat.get(&path_id(film)).unwrap();
    assert_eq!(f.intro, None);
    assert_eq!(f.credits, None);
    assert!(!markers::load(&state).contains_key(&lib.root.join(film).to_string_lossy().to_string()));

    // Chaptered episode kept its chapters and was never written to markers.json.
    let ch = cat.get(&path_id(chap_rel)).unwrap();
    assert_eq!(ch.intro, Some((5.0, 35.0)));
    assert_eq!(ch.credits, Some((50.0, 60.0)));
    assert!(!markers::load(&state).contains_key(&chap_path.to_string_lossy().to_string()));

    // Kept: the next pass listens to nothing, and a fresh catalog has the same markers.
    assert!(state.join("markers.json").is_file());
    let again = app.detect_markers(&|| false, Duration::from_secs(600));
    assert_eq!(again.done, 0);
    let fresh = server::library::folder::Catalog::scan(&lib.root, state.parent());
    assert_eq!(fresh.get(&path_id(lone)).unwrap().credits, l.credits);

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
    let (a, _) = app
        .catalog()
        .get(&path_id(&rel))
        .unwrap()
        .intro
        .expect("new intro");
    assert!(near(a, 9.0, 1.0), "new episode's intro from {a}");
}
