//! Intros and credits found by listening: synthetic episodes share a title tune at different
//! points and an end tune, a film ends on rolling credits. Skipped when ffmpeg can't
//! fingerprint sound.

use crate::util::Library;
use core_engine::catalog::path_id;
use core_engine::markers;
use core_engine::{Config, Server};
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
fn episodes_get_their_shared_intro_and_credits_and_films_their_rolling_credits() {
    let _one_at_a_time = crate::util::ffmpeg_lock();
    if !core_engine::audio_decode::available() || !markers::chromaprint_available() {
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
    let film = "Movies/A Film (2020)/A Film (2020).mkv";
    clip(&lib.root.join(film), 80.0, &[], 9, Some(52.0));

    let state = lib.dir.join("state");
    let mut cfg = Config::new(&lib.root);
    cfg.state = Some(state.clone());
    let core = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let app = core.app();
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
    let f = cat.get(&path_id(film)).unwrap();
    assert_eq!(f.intro, None);
    let (a, b) = f.credits.expect("rolling credits");
    assert!(
        near(a, 52.0, 0.5) && near(b, 80.0, 0.5),
        "film credits {a}..{b}"
    );

    // Kept: the next pass listens to nothing, and a fresh catalog has the same markers.
    assert!(state.join("markers.json").is_file());
    let again = app.detect_markers(&|| false, Duration::from_secs(600));
    assert_eq!(again.done, 0);
    let fresh = core_engine::catalog::Catalog::scan(&lib.root, Some(&state));
    assert_eq!(fresh.get(&path_id(film)).unwrap().credits, f.credits);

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
