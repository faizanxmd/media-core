//! Reading the library folder: films, shows, seasons, episodes, subtitles beside videos, what
//! older servers saved about them, and item ids that must never change.

use crate::util;

use server::doors::auth::Auth;
use server::library::folder::{path_id, Folder};
use server::library::media_info::{AR_VERSION, MI_LEGACY, MI_VERSION};
use server::library::{Found, StorageKind};
use server::App;
use shared::json::Value;
use util::*;

/// Progress and bookmarks hang on these ids, so they are written down here.
#[test]
fn ids_never_change() {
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
fn reads_films_and_shows() {
    let lib = library();
    let folder = Folder::read(&lib.root);
    let titles = folder.films.iter().map(|f| (f.title.as_str(), f.year));
    // By title, "The" dropped; folders with no video and dot-names left out.
    assert_eq!(
        titles.collect::<Vec<_>>(),
        [
            ("The Big One", 1999),
            ("A Film", 2024),
            ("Loose File", 2001)
        ]
    );
    let film = &folder.films[1];
    assert_eq!(film.id, path_id("Movies/A Film (2024)/A Film (2024).mkv"));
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
    assert_eq!(folder.films[2].id, path_id("Movies/Loose File (2001).mkv"));

    // "A Show" sorts under S, after "Odd Show". A show folder with no video is left out.
    let [odd, show] = &folder.shows[..] else {
        panic!("{:?}", folder.shows);
    };
    assert_eq!(show.title, "A Show");
    assert_eq!(show.id, path_id("TV Shows/A Show"));
    let seasons = show.seasons.iter();
    let seasons: Vec<_> = seasons
        .map(|s| (s.number, s.episodes.len(), s.id.clone()))
        .collect();
    assert_eq!(
        seasons,
        [
            (1, 3, path_id("TV Shows/A Show#s1")),
            (2, 1, path_id("TV Shows/A Show#s2")),
            (0, 1, path_id("TV Shows/A Show#s0")),
        ],
        "specials last"
    );
    // An episode with no number goes after the numbered ones, named by its file.
    let first = &show.seasons[0].episodes;
    let eps = first.iter().map(|e| (e.season, e.episode, &*e.title));
    assert_eq!(
        eps.collect::<Vec<_>>(),
        [(1, 1, "Episode 1"), (1, 2, "Episode 2"), (1, 3, "Pilot")]
    );
    let e1 = "TV Shows/A Show/Season 01/A Show - S01E01.mkv";
    assert_eq!(first[0].id, path_id(e1));
    assert_eq!(first[0].subs.len(), 1);
    assert_eq!(first[0].subs[0].mime, "text/x-ssa");

    assert_eq!((odd.title.as_str(), odd.year), ("Odd Show", 2010));
    let ep = &odd.seasons[0].episodes[0];
    assert_eq!((ep.season, ep.episode), (3, 4));

    // Nothing with a dot-name made it in.
    for v in folder.videos() {
        assert!(!v.rel.contains("/."), "{}", v.rel);
    }
}

#[test]
fn an_empty_or_missing_library_is_an_empty_folder() {
    let lib = Library::new();
    for root in [&lib.root, &lib.dir.join("nowhere")] {
        let folder = Folder::read(root);
        assert!(folder.films.is_empty() && folder.shows.is_empty());
    }
}

const FILM: &str = "Movies/A Film (2024)/A Film (2024).mkv";

fn open(lib: &Library) -> App {
    let state = Some(lib.dir.join("state"));
    App::new(&lib.root, state, Auth::new(None, None, true), "Test".into())
}

fn found(app: &App, id: &str) -> Found {
    app.library.by_app_id(id).unwrap().unwrap()
}

fn file_time(lib: &Library, rel: &str) -> u64 {
    let m = std::fs::metadata(lib.root.join(rel)).unwrap();
    let since = std::time::UNIX_EPOCH;
    let at = m.modified().unwrap().duration_since(since).unwrap();
    at.as_secs()
}

/// `mediainfo.json` as an older server left it for the film.
fn old_details(lib: &Library, version: i64, shape: i64) -> String {
    format!(
        r#"{{"{}":{{"size":300,"mtime":{},"v":{version},"arv":{shape},"info":{{"res":"4K","vbits":10,"ar":2.39,"dur":5400,"chapters":[{{"start":0,"end":90,"title":"Intro"}},{{"start":90,"end":5000}},{{"start":5000,"end":5400,"title":"End Credits"}}]}}}}}}"#,
        lib.root.join(FILM).display(),
        file_time(lib, FILM),
    )
}

/// What older servers kept in files comes into the database once, and the files stay.
#[test]
fn brings_in_what_older_servers_saved() {
    let lib = library();
    let state = lib.dir.join("state");
    let info = old_details(&lib, MI_VERSION, AR_VERSION);
    touch(&state, "v2/mediainfo.json", info.as_bytes());
    // The place before that one is passed over.
    touch(&state, "mediainfo.json", b"{}");
    let e1 = "TV Shows/A Show/Season 01/A Show - S01E01.mkv";
    let entry = |rel: &str, size: u64| {
        let (path, at) = (lib.root.join(rel), file_time(&lib, rel));
        let path = path.display();
        format!(
            r#""{path}":{{"size":{size},"mtime":{at},"peers":2,"v":1,"intro":[3,63],"credits":[900,960]}}"#
        )
    };
    let big = "Movies/The Big One (1999)/The Big One (1999).mp4";
    let heard = format!("{{{},{}}}", entry(e1, 5), entry(big, 50));
    touch(&state, "v2/markers.json", heard.as_bytes());
    let tmdb: [(&str, &[u8]); 4] = [
        (
            "tmdb/matches.json",
            br#"{"Movies/A Film (2024)":{"id":11,"at":1,"pinned":true},"TV Shows/A Show":{"id":22,"at":1}}"#,
        ),
        (
            "tmdb/movies.json",
            br#"{"11":{"tmdb":11,"title":"A Film","poster":"/p.jpg","cast":[{"name":"Jo Actor"}]}}"#,
        ),
        (
            "tmdb/shows.json",
            br#"{"22":{"tmdb":22,"title":"A Show","poster":"/show.jpg","logo":"/logo.png"}}"#,
        ),
        (
            "tmdb/seasons.json",
            br#"{"22/1":{"title":"Season 1","poster":"/s1.jpg","at":5,"episodes":{"1":{"title":"The Start","still":"/e1.jpg"}}}}"#,
        ),
    ];
    for (file, text) in tmdb {
        touch(&state, file, text);
    }

    let check = |app: &App| {
        let film = found(app, &path_id(FILM));
        let info = film.file.unwrap().mediainfo.unwrap();
        assert_eq!((info.s("res"), info.n("ar")), ("4K", 2.39));
        assert_eq!(info.n("vbits") as i64, 10);
        let edition = film.edition.unwrap();
        assert_eq!(edition.intro, Some((0.0, 90.0)));
        assert_eq!(edition.credits, Some((5000.0, 5400.0)));
        assert_eq!(film.title.metadata.unwrap().s("poster"), "/p.jpg");

        let of = |id: &str| found(app, id).title;
        let show = of(&path_id("TV Shows/A Show"));
        assert_eq!(show.metadata.unwrap().s("logo"), "/logo.png");
        let season = of(&path_id("TV Shows/A Show#s1")).metadata.unwrap();
        assert_eq!(season.s("poster"), "/s1.jpg");
        assert!(season.get("episodes").is_none() && season.get("at").is_none());
        let ep = found(app, &path_id(e1));
        assert_eq!(ep.title.title, "The Start", "TMDB's episode name");
        assert_eq!(ep.title.metadata.unwrap().s("still"), "/e1.jpg");
        let heard = ep.edition.unwrap();
        assert_eq!(heard.intro, Some((3.0, 63.0)));
        assert_eq!(heard.credits, Some((900.0, 960.0)));
        // Nobody listens to films, though some old entries are of one.
        assert_eq!(found(app, &path_id(big)).edition.unwrap().credits, None);
    };
    check(&open(&lib));
    assert_eq!(
        std::fs::read(state.join("v2/mediainfo.json")).unwrap(),
        info.as_bytes()
    );
    // The database has it all now.
    for file in ["v2/mediainfo.json", "v2/markers.json", "tmdb/matches.json"] {
        std::fs::remove_file(state.join(file)).unwrap();
    }
    check(&open(&lib));
}

#[test]
fn old_details_are_used_only_for_the_same_file_and_a_version_that_still_says_enough() {
    let details = |version, shape, change: bool| -> Option<Value> {
        let lib = library();
        let info = old_details(&lib, version, shape);
        touch(&lib.dir.join("state"), "v2/mediainfo.json", info.as_bytes());
        if change {
            std::fs::write(lib.root.join(FILM), [0u8; 301]).unwrap();
        }
        let app = open(&lib);
        let film = found(&app, &path_id(FILM));
        assert_eq!(film.locations[0].kind, StorageKind::LocalPermanent);
        film.file.unwrap().mediainfo
    };
    // An older version stays in use until the background worker has read the file again, but
    // not a shape measured in another way.
    let legacy = details(MI_LEGACY, 0, false).unwrap();
    assert_eq!(legacy.s("res"), "4K");
    assert!(legacy.get("ar").is_none());
    assert_eq!(details(MI_LEGACY - 1, 0, false), None);
    // A changed file isn't described by what was saved for the old one.
    assert_eq!(details(MI_VERSION, AR_VERSION, true), None);
}
