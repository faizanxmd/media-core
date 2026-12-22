//! The library scan: films, shows, seasons, episodes, subtitles beside videos, what the Go
//! engine saved about them, and item ids identical to the Go engine's.

use crate::util;

use server::library::catalog::{path_id, Catalog, Kind};
use util::*;

/// Ids from the Go engine's own `pathID` (`engine/catalog.go`), worked out with Go.
#[test]
fn ids_match_the_go_engine() {
    for (rel, id) in [
        ("Movies/A Film (2024)/A Film (2024).mkv", "1ac3856c5e97"),
        ("TV Shows/A Show", "6ef066be83c1"),
        ("TV Shows/A Show#s1", "1e2441dc9618"),
        (
            "TV Shows/A Show/Season 01/A Show - S01E01.mkv",
            "834ed058fd2b",
        ),
        ("Movies/Ünïcode (2020)/Ünïcode (2020).mp4", "4a3ff4dfec93"),
    ] {
        assert_eq!(path_id(rel), id, "{rel}");
    }
}

fn library() -> Library {
    let lib = Library::new();
    let r = &lib.root;
    touch(r, "Movies/A Film (2024)/A Film (2024).mkv", &[0; 300]);
    touch(r, "Movies/A Film (2024)/A Film (2024).en.srt", b"1\n");
    touch(
        r,
        "Movies/A Film (2024)/A Film (2024).en.forced.srt",
        b"1\n",
    );
    touch(r, "Movies/A Film (2024)/A Film (2024).hin.sdh.vtt", b"x");
    touch(r, "Movies/A Film (2024)/A Film (2024).txt", b"x");
    touch(r, "Movies/A Film (2024)/sample.mkv", &[0; 10]);
    touch(r, "Movies/A Film (2024)/extras/trailer.mp4", &[0; 100]);
    touch(
        r,
        "Movies/The Big One (1999)/The Big One (1999).mp4",
        &[0; 50],
    );
    touch(r, "Movies/Loose File (2001).mkv", &[0; 20]);
    touch(r, "Movies/.incoming/Half (2025).mkv", &[0; 20]);
    touch(r, "Movies/Empty (2020)/notes.txt", b"x");
    touch(r, "Movies/.hidden.mkv", &[0; 5]);
    let show = "TV Shows/A Show";
    touch(r, &format!("{show}/Season 01/A Show - S01E02.mkv"), &[0; 7]);
    touch(r, &format!("{show}/Season 01/A Show - S01E01.mkv"), &[0; 5]);
    touch(r, &format!("{show}/Season 01/A Show - S01E01.en.ass"), b"x");
    touch(r, &format!("{show}/Season 01/Pilot.mkv"), &[0; 3]);
    touch(
        r,
        &format!("{show}/Season 01/.A Show - S01E09.mkv"),
        &[0; 3],
    );
    touch(r, &format!("{show}/Season 02/A Show - S02E01.mkv"), &[0; 9]);
    touch(r, &format!("{show}/Specials/A Show - S00E01.mkv"), &[0; 2]);
    touch(r, &format!("{show}/.convert/A Show - S03E01.mkv"), &[0; 2]);
    touch(r, "TV Shows/No Episodes/notes.txt", b"x");
    touch(r, "TV Shows/Odd Show (2010)/S3/Odd Show 3x04.mkv", &[0; 1]);
    lib
}

#[test]
fn scans_films_and_shows_as_go_does() {
    let lib = library();
    let c = Catalog::scan(&lib.root, None);

    let films: Vec<_> = c.movies.iter().map(|&i| c.item(i)).collect();
    let titles: Vec<_> = films.iter().map(|f| (f.title.as_str(), f.year)).collect();
    // By title, "The" dropped; folders with no video and dot-names left out.
    assert_eq!(
        titles,
        [
            ("The Big One", 1999),
            ("A Film", 2024),
            ("Loose File", 2001)
        ]
    );
    let film = films[1];
    assert_eq!(film.id, path_id("Movies/A Film (2024)/A Film (2024).mkv"));
    assert_eq!(film.kind, Kind::Movie);
    assert_eq!(film.size, 300);
    assert_eq!(film.rel, "Movies/A Film (2024)/A Film (2024).mkv");
    assert!(film.added > 0);
    let subs: Vec<_> = film
        .subs
        .iter()
        .map(|s| (s.lang.as_str(), s.label.as_str(), s.mime, s.forced))
        .collect();
    assert_eq!(
        subs,
        [
            ("en", "English (forced)", "application/x-subrip", true),
            ("en", "English", "application/x-subrip", false),
            ("hin", "Hindi SDH", "text/vtt", false),
        ]
    );
    let loose = films[2];
    assert_eq!(loose.id, path_id("Movies/Loose File (2001).mkv"));

    assert_eq!(c.shows.len(), 2, "a show folder with no video is left out");
    // "A Show" sorts under S, after "Odd Show".
    let show = c.item(c.shows[1]);
    assert_eq!((show.title.as_str(), show.kind), ("A Show", Kind::Show));
    assert_eq!(show.id, path_id("TV Shows/A Show"));
    assert_eq!(show.count, 5);
    assert_eq!(show.size, 7 + 5 + 3 + 9 + 2);
    let seasons: Vec<_> = show
        .seasons
        .iter()
        .map(|&s| {
            let s = c.item(s);
            (s.title.as_str(), s.season, s.count, s.id.clone())
        })
        .collect();
    assert_eq!(
        seasons,
        [
            ("Season 1", 1, 3, path_id("TV Shows/A Show#s1")),
            ("Season 2", 2, 1, path_id("TV Shows/A Show#s2")),
            ("Specials", 0, 1, path_id("TV Shows/A Show#s0")),
        ],
        "specials last"
    );
    let s1 = c.item(show.seasons[0]);
    let eps: Vec<_> = s1
        .eps
        .iter()
        .map(|&e| {
            let e = c.item(e);
            (
                e.episode,
                e.title.as_str(),
                e.show.as_str(),
                e.show_id == show.id,
            )
        })
        .collect();
    // An episode with no number goes after the numbered ones, named by its file.
    assert_eq!(
        eps,
        [
            (1, "Episode 1", "A Show", true),
            (2, "Episode 2", "A Show", true),
            (3, "Pilot", "A Show", true),
        ]
    );
    let e1 = c.item(s1.eps[0]);
    assert_eq!(
        e1.id,
        path_id("TV Shows/A Show/Season 01/A Show - S01E01.mkv")
    );
    assert_eq!(e1.subs.len(), 1);
    assert_eq!(e1.subs[0].mime, "text/x-ssa");

    // Viewing order: the main run, then specials; and what comes next.
    let order: Vec<_> = c
        .episodes_of(c.shows[1])
        .iter()
        .map(|&e| (c.item(e).season, c.item(e).episode))
        .collect();
    assert_eq!(order, [(1, 1), (1, 2), (1, 3), (2, 1), (0, 1)]);
    let next = c.next_episode(s1.eps[2]).unwrap();
    assert_eq!((c.item(next).season, c.item(next).episode), (2, 1));

    let odd = c.item(c.shows[0]);
    assert_eq!((odd.title.as_str(), odd.year), ("Odd Show", 2010));
    let ep = c.item(c.item(odd.seasons[0]).eps[0]);
    assert_eq!((ep.season, ep.episode), (3, 4));

    // Nothing with a dot-name made it in.
    for i in 0..c.len() {
        let rel = &c.item(i).rel;
        assert!(!rel.contains("/."), "{rel}");
    }
}

#[test]
fn reads_what_the_go_engine_saved() {
    let lib = library();
    let state = lib.dir.join("state");
    let film = lib.root.join("Movies/A Film (2024)/A Film (2024).mkv");
    let m = std::fs::metadata(&film).unwrap();
    let mtime = m
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let v = server::library::media_info::MI_VERSION;
    let arv = server::library::media_info::AR_VERSION;
    let info = format!(
        r#"{{"{}":{{"size":300,"mtime":{mtime},"v":{v},"arv":{arv},"info":{{"res":"4K","vbits":10,"ar":2.39,"dur":5400,"chapters":[{{"start":0,"end":90,"title":"Intro"}},{{"start":90,"end":5000}},{{"start":5000,"end":5400,"title":"End Credits"}}]}}}}}}"#,
        film.display()
    );
    touch(&state, "mediainfo.json", info.as_bytes());
    touch(
        &state,
        "tmdb/matches.json",
        br#"{"Movies/A Film (2024)":{"id":11,"at":1},"TV Shows/A Show":{"id":22,"at":1}}"#,
    );
    touch(
        &state,
        "tmdb/movies.json",
        br#"{"11":{"tmdb":11,"title":"A Film","poster":"/p.jpg","cast":[{"name":"Jo Actor"}]}}"#,
    );
    touch(
        &state,
        "tmdb/shows.json",
        br#"{"22":{"tmdb":22,"title":"A Show","poster":"/show.jpg","logo":"/logo.png"}}"#,
    );
    touch(
        &state,
        "tmdb/seasons.json",
        br#"{"22/1":{"title":"Season 1","poster":"/s1.jpg","at":5,"episodes":{"1":{"title":"The Start","still":"/e1.jpg"}}}}"#,
    );
    let c = Catalog::scan(&lib.root, Some(&state));
    let f = c
        .get(&path_id("Movies/A Film (2024)/A Film (2024).mkv"))
        .unwrap();
    assert_eq!(f.info.as_ref().unwrap().s("res"), "4K");
    assert_eq!(f.info.as_ref().unwrap().n("ar"), 2.39);
    assert_eq!(f.info.as_ref().unwrap().n("vbits") as i64, 10);
    assert_eq!(f.intro, Some((0.0, 90.0)));
    assert_eq!(f.credits, Some((5000.0, 5400.0)));
    assert_eq!(f.meta.as_ref().unwrap().s("poster"), "/p.jpg");

    let show = c.get(&path_id("TV Shows/A Show")).unwrap();
    assert_eq!(show.meta.as_ref().unwrap().s("logo"), "/logo.png");
    let s1 = c.item(show.seasons[0]);
    let sm = s1.meta.as_ref().unwrap();
    assert_eq!(sm.s("poster"), "/s1.jpg");
    assert!(sm.get("episodes").is_none() && sm.get("at").is_none());
    let e1 = c.item(s1.eps[0]);
    assert_eq!(e1.title, "The Start", "TMDB's episode name");
    assert_eq!(e1.meta.as_ref().unwrap().s("still"), "/e1.jpg");

    // Legacy v7 entries remain readable/usable while awaiting background upgrade, and an `ar`
    // without the current `arv` is withheld until re-checked.
    let legacy = format!(
        r#"{{"{}":{{"size":300,"mtime":{mtime},"v":{},"info":{{"res":"4K","ar":2.39,"dur":5400}}}}}}"#,
        film.display(),
        server::library::media_info::MI_LEGACY
    );
    touch(&state, "mediainfo.json", legacy.as_bytes());
    let c = Catalog::scan(&lib.root, Some(&state));
    let f = c
        .get(&path_id("Movies/A Film (2024)/A Film (2024).mkv"))
        .unwrap();
    assert_eq!(f.info.as_ref().unwrap().s("res"), "4K");
    assert!(f.info.as_ref().unwrap().get("ar").is_none());

    // Entries older than MI_LEGACY are ignored so they re-probe cleanly on upgrade.
    let stale_v = format!(
        r#"{{"{}":{{"size":300,"mtime":{mtime},"v":{},"info":{{"res":"4K","dur":5400}}}}}}"#,
        film.display(),
        server::library::media_info::MI_LEGACY - 1
    );
    touch(&state, "mediainfo.json", stale_v.as_bytes());
    let c = Catalog::scan(&lib.root, Some(&state));
    let f = c
        .get(&path_id("Movies/A Film (2024)/A Film (2024).mkv"))
        .unwrap();
    assert!(f.info.is_none());

    // A changed file isn't described by details saved for the old one.
    touch(&state, "mediainfo.json", info.as_bytes());
    std::fs::write(&film, [0u8; 301]).unwrap();
    let c = Catalog::scan(&lib.root, Some(&state));
    let f = c
        .get(&path_id("Movies/A Film (2024)/A Film (2024).mkv"))
        .unwrap();
    assert!(f.info.is_none());
}

#[test]
fn an_empty_or_missing_library_is_an_empty_catalog() {
    let lib = Library::new();
    let c = Catalog::scan(&lib.root, None);
    assert!(c.is_empty() && c.movies.is_empty() && c.shows.is_empty());
    let c = Catalog::scan(&lib.dir.join("nowhere"), None);
    assert!(c.is_empty());
}
