//! The whole server working as one: the app opens an episode's page over HTTP, which parses
//! its file on the `core://` side; the player gets a head start on that item by id, takes it over on Play,
//! scrubs and lets go near the end; the app reports the position; and Home's Continue Watching
//! moves on to the next episode.

use crate::common;
use crate::util;

use common::*;
use playback::player::{HeadStart, HeadStartState, Options, Phase, SeekMode};
use server::library::folder::path_id;
use server::{Config, Server};
use shared::Us;
use std::time::{Duration, Instant};
use util::*;

const KEY: &str = "mc_made-up-interlock-key";
const EP1: &str = "TV Shows/A Show/Season 01/A Show - S01E01.mkv";
const EP2: &str = "TV Shows/A Show/Season 01/A Show - S01E02.mkv";

#[test]
fn item_page_warms_play_scrub_report_and_continue_watching() {
    let lib = Library::new();
    lib.add("clip.mkv", EP1);
    lib.add("clip.mkv", EP2);
    let state = lib.dir.join("state");
    pair_device(&state, KEY, "tv");
    let mut cfg = Config::new(&lib.root);
    cfg.state = Some(state.clone());
    let core = Server::bind("127.0.0.1:0", cfg).unwrap().spawn();
    let http = serve_http(&core);
    let api = http.addr();
    let (e1, e2) = (path_id(EP1), path_id(EP2));

    // The app opens the episode's page: its file is parsed before anyone presses Play.
    assert!(!core.is_warm(&e1));
    let page = get(api, &format!("/api/v1/item/{e1}"), Some(KEY));
    assert_eq!(page.status, 200);
    assert_eq!(page.json().get("next").unwrap().s("id"), e2);
    let t = Instant::now();
    while !core.is_warm(&e1) || core.warming() > 0 {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the page didn't warm the film"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(core.stats().connections, 0, "warmed without the player");
    let manifest = core.manifest(&e1).unwrap();
    let duration = manifest.info.duration.unwrap();

    // The player gets a head start on the item by id, with the device's key, then Play takes it over.
    let opts = Options {
        http: shared::bytes::HttpOptions {
            headers: vec![("Authorization".into(), format!("Bearer {KEY}"))],
            ..Options::default().http
        },
        ..Options::default()
    };
    let url = core.url(&e1);
    assert!(url.ends_with(&format!("/{e1}")), "{url}");
    let dev = sim();
    let pw = HeadStart::begin(&url, dev.clone(), opts.clone());
    assert_eq!(pw.wait(Duration::from_secs(5)), HeadStartState::Ready);
    let s = core.stats();
    assert_eq!(s.opens_cold, 0, "the open found the film parsed: {s:?}");
    assert_eq!(s.opens_forked, 1, "{s:?}");

    let pressed = Instant::now();
    let mut r = start_prepared(pw, dev, opts);
    r.wait(5.0, "the first picture", |r| r.first_frame());
    eprintln!("Play to first picture: {:?}", pressed.elapsed());
    r.wait(5.0, "playing", |r| r.shown_from(Us::ZERO) >= 12);

    // A scrub near the end, and letting go there.
    let to = duration - Us::from_ms(1_500);
    r.p().scrub(to);
    r.wait(2.0, "the preview", |r| {
        r.p().snapshot().stats.scrub_frames >= 1
    });
    r.p().commit_scrub(to, SeekMode::Exact);
    r.wait(4.0, "playing on from there", |r| r.shown_from(to) >= 12);
    let snap = r.p().snapshot();
    assert!(!snap.scrubbing && snap.playing, "{snap:?}");
    assert_eq!(snap.phase, Some(Phase::Ready));
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    let s = core.stats();
    assert_eq!(s.connections, 1, "one connection the whole way: {s:?}");
    assert!(s.scrubs >= 1, "{s:?}");
    let pos = snap.position;
    r.close();

    // The app reports where it is: past 90%, so the episode is finished.
    let body = format!(
        r#"{{"id":"{e1}","pos":{},"dur":{}}}"#,
        pos.ms(),
        duration.ms()
    );
    let w = post_json(api, "/api/v1/progress", Some(KEY), &body).json();
    assert_eq!(w.get("watched").unwrap().bool(), Some(true), "{body}");

    // Continue Watching now offers the next episode, and the show's Play button starts it.
    let home = get(api, "/api/v1/home", Some(KEY)).json();
    let cont = home.get("continue").unwrap().arr();
    assert_eq!(cont.len(), 1, "{}", home.to_json());
    // And its file is parsed meanwhile: Play is one press away.
    let t = Instant::now();
    while !core.is_warm(&e2) {
        assert!(t.elapsed() < Duration::from_secs(10), "not made ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(cont[0].s("id"), e2);
    let show = get(
        api,
        &format!("/api/v1/item/{}", path_id("TV Shows/A Show")),
        Some(KEY),
    )
    .json();
    assert_eq!(show.get("up_next").unwrap().s("id"), e2);
    assert_eq!(show.get("item").unwrap().n("unseen"), 1.0);
    // And the show's page warmed the next episode for its Play.
    let t = Instant::now();
    while !core.is_warm(&e2) {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "up next wasn't warmed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // It's in the v2 library for the other apps (v1's `watch.json` is never written).
    core.shutdown();
    let db = server::library::Library::open(&state.join("v2")).unwrap();
    assert!(db.latest_progress(&e1).unwrap().unwrap().watched);
    assert!(!state.join("watch.json").exists());
    http.shutdown();
}
