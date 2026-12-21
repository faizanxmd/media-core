//! Library catalog scanning integration test.

use crate::util::*;
use core_engine::catalog::{path_id, Catalog, Kind};

#[test]
fn scans_movies_shows_subtitles_and_ignores_hidden_entries() {
    assert_eq!(
        path_id("Movies/A Film (2024)/A Film (2024).mkv"),
        "1ac3856c5e97"
    );
    let lib = Library::new();
    let r = &lib.root;
    touch(r, "Movies/A Film (2024)/A Film (2024).mkv", &[0; 300]);
    touch(
        r,
        "Movies/A Film (2024)/A Film (2024).en.forced.srt",
        b"1\n",
    );
    touch(r, "Movies/A Film (2024)/sample.mkv", &[0; 10]);
    touch(r, "Movies/.incoming/Half (2025).mkv", &[0; 20]);
    touch(r, "TV Shows/A Show/Season 01/A Show - S01E01.mkv", &[0; 5]);
    touch(r, "TV Shows/A Show/Season 02/A Show - S02E01.mkv", &[0; 9]);

    let c = Catalog::scan(&lib.root, None);
    assert_eq!(c.movies.len(), 1);
    let film = c.item(c.movies[0]);
    assert_eq!(
        (film.title.as_str(), film.year, film.kind),
        ("A Film", 2024, Kind::Movie)
    );
    assert_eq!(film.subs.len(), 1);
    assert!(film.subs[0].forced);
    assert_eq!(c.shows.len(), 1);
    let show = c.item(c.shows[0]);
    assert_eq!(show.count, 2);
    let eps = c.episodes_of(c.shows[0]);
    assert_eq!(eps.len(), 2);
    assert_eq!(c.next_episode(eps[0]), Some(eps[1]));
}
