use super::model::{StorageLocation, STEPS};
use super::progress::{apply_report, states_by_title, title_summary, TitleWatch};
use super::store::*;
use super::*;
use crate::library::folder::{path_id, Folder};
use crate::torbox::{Torrent, TorrentFile};
use shared::json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

const GB: u64 = 1_000_000_000;

/// A fresh folder under the system temp dir, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("library-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn touch(root: &Path, rel: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, [0u8; 64]).unwrap();
}

/// Brings the library folder in, as the server does.
fn sync(lib: &Library, root: &Path) -> SyncReport {
    let folder = Folder::read(root);
    lib.sync_folder(&folder, &OldFiles::default()).unwrap()
}

fn torrent(id: u64, hash: &str, name: &str, files: &[(u64, &str, u64)]) -> Torrent {
    Torrent {
        id,
        name: name.to_string(),
        hash: hash.to_string(),
        size: files.iter().map(|f| f.2).sum(),
        progress: 1.0,
        state: "cached".into(),
        cached: true,
        ready: true,
        files: files
            .iter()
            .map(|&(fid, n, size)| TorrentFile {
                id: fid,
                name: format!("{name}/{n}"),
                short_name: n.to_string(),
                size,
                is_video: true,
            })
            .collect(),
    }
}

fn dur_hint(secs: f64) -> TitleHint {
    let mut info = Value::obj();
    info.push("dur", secs);
    TitleHint {
        mediainfo: Some(info),
        ..TitleHint::default()
    }
}

fn progress(pos_ms: i64, dur_ms: i64, at: f64) -> Report {
    Report {
        pos_ms,
        dur_ms,
        at,
        ..Report::default()
    }
}

/// A report on an edition's (first) file.
fn report(lib: &Library, profile: &str, edition: &str, r: &Report) -> WatchState {
    let c = lib.lock();
    let e = need_edition(&c, edition).unwrap();
    let file = files_of(&c, &e.id).unwrap().remove(0);
    apply_report(&c, profile, &e, &file.id, r).unwrap()
}

fn rolled_up(lib: &Library, profile: &str, title: &str) -> TitleWatch {
    let c = lib.lock();
    let states = states_by_title(&c, profile).unwrap();
    title_summary(&c, &states, &need_title(&c, title).unwrap()).unwrap()
}

fn playable(lib: &Library, title: &str) -> bool {
    title_available(&lib.lock(), title).unwrap()
}

fn best(lib: &Library, file: &str) -> StorageLocation {
    best_storage(&lib.lock(), file).unwrap().unwrap()
}

/// The only file of a title's only (or default) edition.
fn sole_file(lib: &Library, title_id: &str) -> MediaFile {
    let eds = lib.editions(title_id).unwrap();
    lib.files(&eds[0].id).unwrap().remove(0)
}

fn find<'a>(items: &'a [Value], id: &str) -> &'a Value {
    items
        .iter()
        .find(|v| v.s("id") == id)
        .unwrap_or_else(|| panic!("{id} not in {items:?}"))
}

#[test]
fn migrates_once_and_reopens_in_wal_mode() {
    let dir = TempDir::new("reopen");
    let v2 = dir.0.join("v2");
    let film_id;
    {
        let lib = Library::open(&v2).unwrap();
        assert_eq!(schema::current_version(&lib.lock()).unwrap(), 3);
        assert_eq!(lib.path().unwrap(), v2.join(DB_FILE));
        let mode: String = lib
            .lock()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = lib
            .lock()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        film_id = insert_title(
            &lib.lock(),
            &NewTitle::new(TitleKind::Movie, "Night Train", 2021),
        )
        .unwrap()
        .id;
    }
    let lib = Library::open(&v2).unwrap();
    assert_eq!(schema::current_version(&lib.lock()).unwrap(), 3);
    let runs: i64 = lib
        .lock()
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(runs, 3, "a reopen runs no migration again");
    let t = lib.get_title(&film_id).unwrap().unwrap();
    assert_eq!((t.title.as_str(), t.year), ("Night Train", 2021));
}

#[test]
fn title_edition_file_location_crud_and_foreign_keys() {
    let lib = Library::open_in_memory().unwrap();
    let mut nt = NewTitle::new(TitleKind::Movie, "The Quiet Harbour", 2018);
    nt.tmdb_id = Some(4242);
    let t = insert_title(&lib.lock(), &nt).unwrap();
    assert_eq!(t.sort_key, "quiet harbour");
    let e = insert_edition(
        &lib.lock(),
        &t.id,
        "Theatrical",
        "Theatrical",
        &Timeline::default(),
    )
    .unwrap();
    assert!(e.is_default, "a title's first edition is its default");
    let facts = FileFacts {
        filename: "The Quiet Harbour (2018).mkv".into(),
        size_bytes: 12 * GB as i64,
        ..FileFacts::default()
    };
    let f = insert_file(&lib.lock(), &e.id, "local:Movies/qh.mkv", &facts).unwrap();
    let again = insert_file(&lib.lock(), &e.id, "local:Movies/qh.mkv", &facts);
    assert!(again.is_err(), "one file is in the library once");
    let loc = LocationUpsert {
        local_path: Some("/srv/media/Movies/qh.mkv".into()),
        rel_path: Some("Movies/qh.mkv".into()),
        available: true,
        ..LocationUpsert::default()
    };
    lib.upsert_location(&f.id, StorageKind::LocalPermanent, &loc)
        .unwrap();
    // The same location again updates the row, never adds one.
    lib.upsert_location(&f.id, StorageKind::LocalPermanent, &loc)
        .unwrap();
    let locs = lib.locations(&f.id).unwrap();
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].kind, StorageKind::LocalPermanent);
    assert_eq!(
        lib.file_by_identity("local:Movies/qh.mkv")
            .unwrap()
            .unwrap()
            .id,
        f.id
    );
    assert!(playable(&lib, &t.id));

    // Foreign keys hold in SQL itself.
    let bad = lib.lock().execute(
        "INSERT INTO editions (id, title_id, label, is_default, created_at)
         VALUES ('e-x', 'no-such-title', 'x', 0, 0)",
        [],
    );
    assert!(bad.is_err(), "an edition must belong to a title");
    // Deleting a title takes its editions, files and locations with it.
    lib.lock()
        .execute("DELETE FROM titles WHERE id = ?1", [&t.id])
        .unwrap();
    assert!(lib.get_edition(&e.id).unwrap().is_none());
    assert!(lib.get_file(&f.id).unwrap().is_none());
    assert!(lib.locations(&f.id).unwrap().is_empty());
}

/// A wrong index makes no wrong answer, only a slow one, so the work is counted.
#[test]
fn one_shows_episodes_cost_the_same_in_a_big_library() {
    let work = |shows: i32| {
        let lib = Library::open_in_memory().unwrap();
        let c = lib.lock();
        let mut season = None;
        for n in 0..shows {
            let show = NewTitle::new(TitleKind::Show, &format!("Show {n}"), 2019);
            let show = insert_title(&c, &show).unwrap();
            let s = ensure_season(&c, &show, 1).unwrap();
            for e in 1..=5 {
                ensure_episode(&c, &s, e, "An Episode").unwrap();
            }
            season = Some(s);
        }
        let season = season.unwrap();
        let show = season.parent_id.clone().unwrap();
        STEPS.set(0);
        assert_eq!(episodes_of(&c, &show).unwrap().len(), 5);
        assert_eq!(episodes_of(&c, &season.id).unwrap().len(), 5);
        ensure_episode(&c, &season, 3, "An Episode").unwrap();
        STEPS.get()
    };
    let (small, big) = (work(5), work(200));
    assert!(big < small * 2, "{small} steps, and {big} in a big library");
}

fn sample_library(root: &Path) {
    touch(
        root,
        "Movies/Paper Moon Rising (2020)/Paper Moon Rising (2020).mkv",
    );
    touch(root, "Movies/Glass River (2016)/Glass River (2016).mp4");
    touch(
        root,
        "TV Shows/Lantern Bay (2019)/Season 01/Lantern Bay - S01E01.mkv",
    );
    touch(
        root,
        "TV Shows/Lantern Bay (2019)/Season 01/Lantern Bay - S01E02.mkv",
    );
    touch(
        root,
        "TV Shows/Lantern Bay (2019)/Season 02/Lantern Bay - S02E01.mkv",
    );
}

#[test]
fn local_sync_keeps_v1_ids_and_marks_removed_files_unavailable() {
    let dir = TempDir::new("local");
    let root = dir.0.join("lib");
    sample_library(&root);
    let lib = Library::open_in_memory().unwrap();
    let r = sync(&lib, &root);
    assert_eq!(r.files_created, 5);
    assert_eq!(r.files_seen, 5);
    // 2 films, 1 show, 2 seasons, 3 episodes.
    assert_eq!(r.titles_created, 8);

    let film_rel = "Movies/Paper Moon Rising (2020)/Paper Moon Rising (2020).mkv";
    let film = lib.by_app_id(&path_id(film_rel)).unwrap().unwrap();
    assert_eq!(film.title.kind, TitleKind::Movie);
    assert_eq!(
        (film.title.title.as_str(), film.title.year),
        ("Paper Moon Rising", 2020)
    );
    let file = film.file.unwrap();
    assert_eq!(file.identity_key, format!("local:{film_rel}"));
    assert_eq!(film.locations.len(), 1);
    assert_eq!(film.locations[0].rel_path.as_deref(), Some(film_rel));
    assert!(film.locations[0].available);

    let show = lib
        .by_app_id(&path_id("TV Shows/Lantern Bay (2019)"))
        .unwrap()
        .unwrap();
    assert_eq!(show.title.kind, TitleKind::Show);
    assert!(show.file.is_none());
    let s1 = lib
        .by_app_id(&path_id("TV Shows/Lantern Bay (2019)#s1"))
        .unwrap()
        .unwrap();
    assert_eq!(s1.title.kind, TitleKind::Season);
    assert_eq!(s1.title.parent_id.as_deref(), Some(show.title.id.as_str()));
    assert_eq!(
        s1.alias.rel_path.as_deref(),
        Some("TV Shows/Lantern Bay (2019)#s1")
    );
    let e2_rel = "TV Shows/Lantern Bay (2019)/Season 01/Lantern Bay - S01E02.mkv";
    let e2 = lib.by_app_id(&path_id(e2_rel)).unwrap().unwrap();
    assert_eq!(e2.title.kind, TitleKind::Episode);
    assert_eq!(
        (e2.title.season_num, e2.title.episode_num),
        (Some(1), Some(2))
    );
    assert_eq!(e2.title.show_id.as_deref(), Some(show.title.id.as_str()));
    assert_eq!(e2.title.parent_id.as_deref(), Some(s1.title.id.as_str()));

    // Syncing again changes nothing.
    let again = sync(&lib, &root);
    assert_eq!(
        (
            again.titles_created,
            again.editions_created,
            again.files_created,
            again.marked_unavailable
        ),
        (0, 0, 0, 0)
    );

    // Watch an episode, then delete its file.
    lib.report_progress("pat", &path_id(e2_rel), &progress(600_000, 1_500_000, 0.0))
        .unwrap();
    // Move the original away and back. Recreating the path would be a new revision.
    let offline = dir.0.join("offline");
    std::fs::rename(root.join(e2_rel), &offline).unwrap();
    let r = sync(&lib, &root);
    assert_eq!(r.marked_unavailable, 1);
    let gone = lib.by_app_id(&path_id(e2_rel)).unwrap().unwrap();
    assert!(!gone.locations[0].available);
    assert!(!playable(&lib, &gone.title.id));
    let w = rolled_up(&lib, "pat", &gone.title.id);
    assert_eq!(
        w.active.unwrap().pos_ms,
        600_000,
        "history outlives the file"
    );
    // Back again: the same file, edition and progress.
    std::fs::rename(offline, root.join(e2_rel)).unwrap();
    sync(&lib, &root);
    let back = lib.by_app_id(&path_id(e2_rel)).unwrap().unwrap();
    assert_eq!(back.file.unwrap().id, gone.file.unwrap().id);
    assert!(back.locations[0].available);
    assert_eq!(
        rolled_up(&lib, "pat", &back.title.id)
            .active
            .unwrap()
            .pos_ms,
        600_000
    );
}

const FILM_HASH: &str = "AAAA1111BBBB2222CCCC3333DDDD4444EEEE5555";
const PACK_HASH: &str = "ffff0000ffff0000ffff0000ffff0000ffff0000";

fn cloud_torrents(film_tid: u64) -> Vec<Torrent> {
    vec![
        torrent(
            film_tid,
            FILM_HASH,
            "Copper.Sky.2022.2160p.WEB-DL.DV.HDR.H265-GRP",
            &[
                (
                    0,
                    "Copper.Sky.2022.2160p.WEB-DL.DV.HDR.H265-GRP.mkv",
                    18 * GB,
                ),
                (1, "Copper.Sky.2022.Sample.mkv", 1_000_000),
            ],
        ),
        torrent(
            502,
            PACK_HASH,
            "Moss.Garden.S01.1080p.WEB-DL.DDP5.1.H.264-GRP",
            &[
                (3, "Moss.Garden.S01E01.1080p.WEB-DL.mkv", 2 * GB),
                (4, "Moss.Garden.S01E02.1080p.WEB-DL.mkv", 2 * GB + 7),
            ],
        ),
    ]
}

#[test]
fn torbox_sync_survives_removal_and_readd_with_a_new_torrent_id() {
    let lib = Library::open_in_memory().unwrap();
    let mut hints = HashMap::new();
    let mut tmdb = Value::obj();
    tmdb.push("title", "Copper Sky");
    hints.insert(
        FILM_HASH.to_ascii_lowercase(),
        TitleHint {
            tmdb_id: Some(9001),
            metadata: Some(tmdb),
            ..dur_hint(7_000.0)
        },
    );
    let r = lib
        .sync_torbox_torrents(&cloud_torrents(501), &hints)
        .unwrap();
    assert_eq!(r.files_created, 3, "the sample is skipped");
    // Film, show, season, two episodes.
    assert_eq!(r.titles_created, 5);

    let key = format!("torbox:{}:0:{}", FILM_HASH.to_ascii_lowercase(), 18 * GB);
    let film_file = lib.file_by_identity(&key).unwrap().unwrap();
    assert_eq!(film_file.duration_ms, Some(7_000_000));
    let legacy = lib.by_app_id("tb_501_0").unwrap().unwrap();
    assert_eq!(legacy.title.title, "Copper Sky");
    assert_eq!(legacy.title.tmdb_id, Some(9001));
    assert_eq!(legacy.file.as_ref().unwrap().id, film_file.id);
    let loc = &legacy.locations[0];
    assert_eq!(loc.kind, StorageKind::TorBoxRemote);
    assert_eq!(loc.torbox_torrent_id, Some(501));
    assert_eq!(
        loc.infohash.as_deref(),
        Some(FILM_HASH.to_ascii_lowercase().as_str())
    );

    let shows = lib.titles(TitleKind::Show).unwrap();
    assert_eq!(shows.len(), 1);
    assert_eq!(shows[0].title, "Moss Garden");
    let seasons = lib.children(&shows[0].id).unwrap();
    assert_eq!(seasons.len(), 1);
    let eps = lib.children(&seasons[0].id).unwrap();
    assert_eq!(
        eps.iter().map(|e| e.episode_num).collect::<Vec<_>>(),
        vec![Some(1), Some(2)]
    );

    // Half-watch the film on the TV, then the torrent is deleted from TorBox.
    let film_v1 = lib.app_id_of(Some("pat"), &legacy.title.id).unwrap();
    assert!(film_v1.starts_with("cloud_"), "{film_v1}");
    lib.report_progress("pat", &film_v1, &progress(1_800_000, 7_000_000, 0.0))
        .unwrap();
    lib.set_thumb_count(&film_file.id, 120).unwrap();
    let r = lib.sync_torbox_torrents(&[], &HashMap::new()).unwrap();
    assert_eq!(r.marked_unavailable, 3);
    assert!(lib.shelf(Some("pat"), TitleKind::Movie).unwrap().is_empty());
    assert!(lib.continue_watching("pat", 10).unwrap().is_empty());

    // Added again: TorBox hands out a new torrent id, the file is the same.
    let r = lib
        .sync_torbox_torrents(&cloud_torrents(777), &HashMap::new())
        .unwrap();
    assert_eq!(
        (r.files_created, r.editions_created, r.titles_created),
        (0, 0, 0)
    );
    let again = lib.file_by_identity(&key).unwrap().unwrap();
    assert_eq!(again.id, film_file.id);
    assert_eq!(again.edition_id, film_file.edition_id);
    assert_eq!(again.thumb_count, 120);
    let r = lib.by_app_id(&film_v1).unwrap().unwrap();
    assert_eq!(r.locations[0].torbox_torrent_id, Some(777));
    assert!(r.locations[0].available);
    // The old and new TorBox ids both reach it.
    assert_eq!(
        lib.by_app_id("tb_777_0").unwrap().unwrap().file.unwrap().id,
        film_file.id
    );
    assert_eq!(
        lib.by_app_id("tb_501_0").unwrap().unwrap().file.unwrap().id,
        film_file.id
    );
    let cw = lib.continue_watching("pat", 10).unwrap();
    assert_eq!(cw.len(), 1);
    assert_eq!(cw[0].state.as_ref().unwrap().pos_ms, 1_800_000);
    let movies = lib.shelf(Some("pat"), TitleKind::Movie).unwrap();
    let m = find(&movies, &film_v1);
    assert_eq!(m.s("source"), "torbox");
    assert_eq!(m.n("torrent_id") as u64, 777);
    assert_eq!(m.get("watch").unwrap().n("pos") as i64, 1_800_000);
}

#[test]
fn editions_are_never_merged_on_a_guess() {
    let lib = Library::open_in_memory().unwrap();
    let torrents = vec![
        torrent(
            11,
            "1111111111111111111111111111111111111111",
            "Iron Meadow 2019 Theatrical 2160p",
            &[(0, "Iron.Meadow.2019.Theatrical.2160p.WEB-DL.mkv", 20 * GB)],
        ),
        torrent(
            12,
            "2222222222222222222222222222222222222222",
            "Iron Meadow 2019 Directors Cut 2160p",
            &[(
                0,
                "Iron.Meadow.2019.Directors.Cut.2160p.WEB-DL.mkv",
                24 * GB,
            )],
        ),
        torrent(
            13,
            "3333333333333333333333333333333333333333",
            "Iron Meadow 2019 1080p",
            &[(0, "Iron.Meadow.2019.1080p.BluRay.mkv", 9 * GB)],
        ),
    ];
    let mut hints = HashMap::new();
    let mut with_tmdb = |hash: &str, secs: f64| {
        hints.insert(
            hash.to_string(),
            TitleHint {
                tmdb_id: Some(555),
                ..dur_hint(secs)
            },
        );
    };
    with_tmdb("1111111111111111111111111111111111111111", 7_200.0);
    with_tmdb("2222222222222222222222222222222222222222", 9_000.0);
    // Same TMDB id, a minute and a half from the theatrical cut: still its own edition.
    with_tmdb("3333333333333333333333333333333333333333", 7_290.0);
    lib.sync_torbox_torrents(&torrents, &hints).unwrap();

    let films = lib.titles(TitleKind::Movie).unwrap();
    assert_eq!(films.len(), 1, "one work");
    let title = &films[0];
    let eds = lib.editions(&title.id).unwrap();
    assert_eq!(eds.len(), 3, "three files, three editions: nothing merged");
    let labels: Vec<&str> = eds.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(labels, vec!["Theatrical", "Director's Cut", "Default"]);
    let (theatrical, dc, bluray) = (&eds[0], &eds[1], &eds[2]);

    // Only the close pair is suggested; the 30-minute longer cut is not.
    let hints = merge_suggestions(&lib.lock(), &title.id).unwrap();
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].keep_edition_id, theatrical.id);
    assert_eq!(hints[0].absorb_edition_id, bluray.id);
    assert_eq!(
        lib.editions(&title.id).unwrap().len(),
        3,
        "a hint merges nothing"
    );

    // Separate timelines.
    let now = now_f64();
    report(
        &lib,
        "pat",
        &theatrical.id,
        &progress(7_000_000, 7_200_000, now - 500.0),
    );
    report(
        &lib,
        "pat",
        &dc.id,
        &progress(3_000_000, 9_000_000, now - 400.0),
    );
    report(
        &lib,
        "pat",
        &bluray.id,
        &progress(1_000_000, 7_290_000, now - 300.0),
    );
    assert!(
        lib.watch_state("pat", &theatrical.id)
            .unwrap()
            .unwrap()
            .watched
    );
    assert_eq!(
        lib.watch_state("pat", &dc.id).unwrap().unwrap().pos_ms,
        3_000_000
    );
    let sum = rolled_up(&lib, "pat", &title.id);
    assert!(sum.watched, "watched if any edition is");
    assert_eq!(
        sum.active.as_ref().unwrap().edition_id,
        bluray.id,
        "the latest part-way"
    );

    // Merging by hand: files and progress move, plays add up, the newer progress wins.
    lib.merge_editions(&theatrical.id, &bluray.id).unwrap();
    assert!(lib.get_edition(&bluray.id).unwrap().is_none());
    assert_eq!(lib.files(&theatrical.id).unwrap().len(), 2);
    let merged = lib.watch_state("pat", &theatrical.id).unwrap().unwrap();
    assert_eq!(
        (merged.pos_ms, merged.watched, merged.plays),
        (1_000_000, false, 1)
    );
    assert!(merge_suggestions(&lib.lock(), &title.id)
        .unwrap()
        .is_empty());
    assert!(matches!(
        lib.merge_editions(&theatrical.id, &theatrical.id),
        Err(Error::Invalid(_))
    ));

    // The v1 id of the absorbed file now resolves to the kept edition.
    let bluray_file = lib
        .file_by_identity(&format!(
            "torbox:3333333333333333333333333333333333333333:0:{}",
            9 * GB
        ))
        .unwrap()
        .unwrap();
    assert_eq!(bluray_file.edition_id, theatrical.id);
    let r = lib.by_app_id("tb_13_0").unwrap().unwrap();
    assert_eq!(r.edition.unwrap().id, theatrical.id);

    // Splitting it back out: a new edition, and the part-way position made on it goes too.
    let split = lib
        .split_file_to_new_edition(&bluray_file.id, "Blu-ray")
        .unwrap();
    assert_eq!(split.label, "Blu-ray");
    assert_eq!(lib.editions(&title.id).unwrap().len(), 3);
    assert_eq!(
        lib.get_file(&bluray_file.id).unwrap().unwrap().edition_id,
        split.id
    );
    assert_eq!(
        lib.watch_state("pat", &split.id).unwrap().unwrap().pos_ms,
        1_000_000
    );
    let old = lib.watch_state("pat", &theatrical.id).unwrap().unwrap();
    assert_eq!((old.pos_ms, old.plays), (0, 1), "history stays");
    let r = lib.by_app_id("tb_13_0").unwrap().unwrap();
    assert_eq!(r.edition.unwrap().id, split.id);
    let theatrical_file = lib.files(&theatrical.id).unwrap().remove(0);
    assert!(matches!(
        lib.split_file_to_new_edition(&theatrical_file.id, "x"),
        Err(Error::Invalid(_))
    ));

    // Editions of different titles never merge.
    let other = insert_title(
        &lib.lock(),
        &NewTitle::new(TitleKind::Movie, "Other Film", 2001),
    )
    .unwrap();
    let oe = insert_edition(
        &lib.lock(),
        &other.id,
        "Default",
        "Default",
        &Timeline::default(),
    )
    .unwrap();
    assert!(matches!(
        lib.merge_editions(&oe.id, &dc.id),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn promoting_a_torbox_file_keeps_file_edition_thumbs_and_progress() {
    let lib = Library::open_in_memory().unwrap();
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let file = sole_file(&lib, &film.id);
    let cloud_id = lib.app_id_of(None, &film.id).unwrap();
    lib.report_progress("pat", &cloud_id, &progress(2_000_000, 7_000_000, 0.0))
        .unwrap();
    lib.set_thumb_count(&file.id, 80).unwrap();
    lib.upsert_sparse_cache(&file.id, "cache/copper", 4 * GB as i64)
        .unwrap();
    assert_eq!(best(&lib, &file.id).kind, StorageKind::TorBoxRemote);
    let v2 = lib
        .title_for_manager(&film.id, Some("pat"), &HashMap::new())
        .unwrap();
    let f0 = &v2.get("editions").unwrap().arr()[0]
        .get("files")
        .unwrap()
        .arr()[0];
    assert_eq!(f0.n("cache_coverage"), 0.222);

    // Downloaded into the library.
    let rel = "Movies/Copper Sky (2022)/Copper Sky (2022).mkv";
    lib.promote_file_to_local_permanent(&file.id, &format!("/srv/media/{rel}"), rel)
        .unwrap();
    assert_eq!(best(&lib, &file.id).kind, StorageKind::LocalPermanent);
    let r = lib.by_app_id(&path_id(rel)).unwrap().unwrap();
    let f = r.file.unwrap();
    assert_eq!(
        (f.id.as_str(), f.edition_id.as_str()),
        (file.id.as_str(), file.edition_id.as_str())
    );
    assert_eq!(f.thumb_count, 80);
    assert_eq!(lib.editions(&film.id).unwrap().len(), 1);
    assert_eq!(
        lib.watch_state("pat", &file.edition_id)
            .unwrap()
            .unwrap()
            .pos_ms,
        2_000_000
    );
    // Still shown under the id it was first given (a phone's offline copy matches).
    assert_eq!(lib.app_id_of(None, &film.id).unwrap(), cloud_id);
    let movies = lib.shelf(Some("pat"), TitleKind::Movie).unwrap();
    assert_eq!(find(&movies, &cloud_id).s("source"), "local");

    // The library scan then finds that file at that path: no new file or edition.
    let dir = TempDir::new("promote");
    let root = dir.0.join("lib");
    touch(&root, rel);
    // A promoted copy has the cloud file's length. Use a sparse fixture.
    std::fs::OpenOptions::new()
        .write(true)
        .open(root.join(rel))
        .unwrap()
        .set_len(file.size_bytes as u64)
        .unwrap();
    let r = sync(&lib, &root);
    assert_eq!((r.files_created, r.editions_created), (0, 0));
    assert_eq!(lib.editions(&film.id).unwrap().len(), 1);
    // TorBox dropping the torrent leaves it playable from the library.
    lib.sync_torbox_torrents(&[], &HashMap::new()).unwrap();
    assert!(playable(&lib, &film.id));
    lib.remove_sparse_cache(&file.id).unwrap();
    assert!(lib
        .locations(&file.id)
        .unwrap()
        .iter()
        .all(|l| l.kind != StorageKind::ManagedSparseCache));
}

#[test]
fn watch_rules_profiles_and_stale_offline_reports() {
    let lib = Library::open_in_memory().unwrap();
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let ed = lib.editions(&film.id).unwrap().remove(0).id;
    let now = now_f64();

    // Opened and closed straight away: nothing recorded.
    let s = report(&lib, "pat", &ed, &progress(5_000, 7_000_000, 0.0));
    assert_eq!(s.pos_ms, 0);
    assert!(lib.watch_state("pat", &ed).unwrap().is_none());

    // The TV plays on in its session.
    let tv = |seq: i64, pos: i64, at: f64| Report {
        order: Some(("tv-1".into(), seq)),
        ..progress(pos, 7_000_000, at)
    };
    report(&lib, "pat", &ed, &tv(1, 1_000_000, now - 60.0));
    report(&lib, "pat", &ed, &tv(3, 3_000_000, now - 30.0));
    // A late duplicate of an earlier report in the same session is dropped.
    let s = report(&lib, "pat", &ed, &tv(2, 2_000_000, now - 20.0));
    assert_eq!(s.pos_ms, 3_000_000);
    // A phone's offline viewing from yesterday, uploaded now, can't undo it.
    let phone = Report {
        order: Some(("phone-9".into(), 1)),
        ..progress(500_000, 7_000_000, now - 86_400.0)
    };
    let s = report(&lib, "pat", &ed, &phone);
    assert_eq!(s.pos_ms, 3_000_000);
    // Other profiles are untouched.
    assert!(lib.watch_state("sam", &ed).unwrap().is_none());
    report(&lib, "sam", &ed, &progress(100_000, 7_000_000, 0.0));
    assert_eq!(
        lib.watch_state("pat", &ed).unwrap().unwrap().pos_ms,
        3_000_000
    );

    // Past 90%: finished, one play; a rewatch is part-way again and keeps the play.
    let s = report(&lib, "pat", &ed, &tv(4, 6_400_000, now - 10.0));
    assert!(s.watched && s.pos_ms == 0 && s.plays == 1);
    let s = report(&lib, "pat", &ed, &tv(5, 600_000, now - 5.0));
    assert!(!s.watched && s.pos_ms == 600_000 && s.plays == 1);
    let s = report(
        &lib,
        "pat",
        &ed,
        &Report {
            ended: true,
            ..tv(6, 0, now)
        },
    );
    assert!(s.watched && s.plays == 2);

    // By hand.
    lib.set_watched("pat", "tb_501_0", false).unwrap();
    let s = lib.watch_state("pat", &ed).unwrap().unwrap();
    assert!(!s.watched && s.pos_ms == 0 && s.plays == 2);
    lib.set_watched("sam", "tb_501_0", true).unwrap();
    assert!(lib.watch_state("sam", &ed).unwrap().unwrap().watched);
    // Sequences stay bounded.
    for n in 0..20 {
        let r = Report {
            order: Some((format!("s{n}"), 1)),
            ..progress(1_000_000 + n, 7_000_000, 0.0)
        };
        report(&lib, "pat", &ed, &r);
    }
    let kept: i64 = lib
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM watch_sequences WHERE profile_id = 'pat' AND edition_id = ?1",
            [&ed],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 8);
}

#[test]
fn continue_watching_and_next_episode_roll_up_editions() {
    let lib = Library::open_in_memory().unwrap();
    let mut torrents = cloud_torrents(501);
    // A second encode of episode 1: its own edition of the same episode.
    torrents.push(torrent(
        503,
        "9999999999999999999999999999999999999999",
        "Moss.Garden.S01E01.2160p.WEB-DL",
        &[(0, "Moss.Garden.S01E01.2160p.WEB-DL.mkv", 5 * GB)],
    ));
    lib.sync_torbox_torrents(&torrents, &HashMap::new())
        .unwrap();
    let show = lib.titles(TitleKind::Show).unwrap().remove(0);
    let season = lib.children(&show.id).unwrap().remove(0);
    let eps = lib.children(&season.id).unwrap();
    assert_eq!(eps.len(), 2, "both encodes of E01 are one episode");
    let (e1, e2) = (&eps[0], &eps[1]);
    let e1_eds = lib.editions(&e1.id).unwrap();
    assert_eq!(e1_eds.len(), 2);

    // Not started: the first episode is next.
    assert_eq!(
        lib.episode_pick("pat", &show.id, None, false)
            .unwrap()
            .unwrap()
            .id,
        e1.id
    );
    let now = now_f64();
    // Finish E01 in its 4K edition.
    report(
        &lib,
        "pat",
        &e1_eds[1].id,
        &Report {
            ended: true,
            ..progress(0, 3_000_000, now - 100.0)
        },
    );
    assert!(rolled_up(&lib, "pat", &e1.id).watched);
    assert_eq!(
        lib.episode_pick("pat", &show.id, None, false)
            .unwrap()
            .unwrap()
            .id,
        e2.id
    );
    // The film part-way, more recently.
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let film_ed = lib.editions(&film.id).unwrap().remove(0);
    report(
        &lib,
        "pat",
        &film_ed.id,
        &progress(1_000_000, 7_000_000, now - 50.0),
    );
    let cw = lib.continue_watching("pat", 10).unwrap();
    assert_eq!(cw.len(), 2);
    assert_eq!(cw[0].title_id, film.id);
    assert_eq!(
        cw[1].title_id, e2.id,
        "the next episode, not the finished one"
    );
    assert_eq!(cw[1].show_id.as_deref(), Some(show.id.as_str()));
    assert!(cw[1].state.is_none());
    assert_eq!(lib.continue_watching("pat", 1).unwrap().len(), 1);
    // Part-way through E02: it is the entry, with its position.
    let e2_ed = lib.editions(&e2.id).unwrap().remove(0);
    report(
        &lib,
        "pat",
        &e2_ed.id,
        &progress(900_000, 3_000_000, now - 10.0),
    );
    let cw = lib.continue_watching("pat", 10).unwrap();
    assert_eq!(cw[0].title_id, e2.id);
    assert_eq!(cw[0].state.as_ref().unwrap().pos_ms, 900_000);
    assert_eq!(
        lib.episode_pick("pat", &show.id, None, false)
            .unwrap()
            .unwrap()
            .id,
        e2.id
    );
    // Finished: caught up.
    lib.set_watched("pat", &lib.app_id_of(None, &e2.id).unwrap(), true)
        .unwrap();
    assert!(lib
        .episode_pick("pat", &show.id, None, false)
        .unwrap()
        .is_none());
    let sum = rolled_up(&lib, "pat", &show.id);
    assert!(sum.watched);
    assert_eq!((sum.unseen, sum.total), (0, 2));
    assert_eq!(lib.episode_after(&e1.id).unwrap().unwrap().id, e2.id);
    assert!(lib.episode_after(&e2.id).unwrap().is_none());
    // Another profile sees none of it.
    assert!(lib.continue_watching("sam", 10).unwrap().is_empty());
    let v1 = lib.continue_watching_for_app("pat", 10).unwrap();
    assert_eq!(v1.len(), 1);
    assert_eq!(v1[0].s("type"), "movie");
}

#[test]
fn the_shelf_shows_what_the_folder_holds() {
    let dir = TempDir::new("parity");
    let root = dir.0.join("lib");
    sample_library(&root);
    let folder = Folder::read(&root);
    let lib = Library::open_in_memory().unwrap();
    sync(&lib, &root);

    let movies = lib.shelf(Some("pat"), TitleKind::Movie).unwrap();
    assert_eq!(movies.len(), folder.films.len());
    for (it, v) in folder.films.iter().zip(&movies) {
        assert_eq!(v.s("id"), it.id, "same order, same ids");
        assert_eq!(v.s("type"), "movie");
        assert_eq!(v.s("source"), "local");
        assert_eq!(v.s("title"), it.title);
        assert_eq!(v.n("year") as i32, it.year);
        assert_eq!(v.n("size") as i64, it.size);
        assert_eq!(v.n("added") as i64, it.added);
    }
    let shows = lib.shelf(Some("pat"), TitleKind::Show).unwrap();
    assert_eq!(shows.len(), folder.shows.len());
    let on_disk = &folder.shows[0];
    let show = find(&shows, &on_disk.id);
    assert_eq!(show.s("title"), on_disk.title);
    assert_eq!(show.n("count") as usize, 3);
    assert_eq!(show.n("size") as i64, 3 * 64);
    assert_eq!(show.n("unseen") as usize, 3);

    let deep = lib.item_for_app(Some("pat"), &on_disk.id).unwrap().unwrap();
    let seasons = deep.get("seasons").unwrap().arr();
    assert_eq!(seasons.len(), on_disk.seasons.len());
    for (s, there) in seasons.iter().zip(&on_disk.seasons) {
        assert_eq!(s.s("id"), there.id);
        assert_eq!(s.s("show_id"), on_disk.id);
        assert_eq!(s.n("season") as i32, there.number);
        assert_eq!(s.n("count") as usize, there.episodes.len());
    }
    let s1 = &on_disk.seasons[0];
    let season = lib.item_for_app(Some("pat"), &s1.id).unwrap().unwrap();
    let eps = season.get("episodes").unwrap().arr();
    assert_eq!(eps.len(), s1.episodes.len());
    for (e, there) in eps.iter().zip(&s1.episodes) {
        assert_eq!(e.s("id"), there.id);
        assert_eq!(e.s("type"), "episode");
        assert_eq!(e.s("show_id"), on_disk.id);
        assert_eq!(e.s("show"), on_disk.title);
        assert_eq!(e.n("season") as i32, there.season);
        assert_eq!(e.n("episode") as i32, there.episode);
        assert_eq!(e.s("title"), there.title);
    }

    // The folder as the database has it.
    let titles = lib.local_titles().unwrap();
    let ids: Vec<&str> = titles.iter().map(|t| t.app_id.as_str()).collect();
    let films = folder.films.iter().map(|f| f.id.as_str());
    assert_eq!(ids, films.chain([on_disk.id.as_str()]).collect::<Vec<_>>());
    let kept = titles.last().unwrap();
    assert_eq!((kept.folder.as_str(), kept.size), (&*on_disk.folder, 192));
    assert_eq!(kept.episodes, [(1, 1), (1, 2), (2, 1)]);
    assert_eq!((kept.seasons(), kept.items()), (vec![1, 2], 6));

    // Progress through v1 ids shows up in v1 items.
    let ep = &s1.episodes[0];
    lib.report_progress("pat", &ep.id, &progress(700_000, 1_400_000, 0.0))
        .unwrap();
    let item = lib.item_for_app(Some("pat"), &ep.id).unwrap().unwrap();
    let w = item.get("watch").unwrap();
    assert_eq!(w.n("pos") as i64, 700_000);
    assert_eq!(w.get("watched").and_then(Value::bool), Some(false));
    assert!(lib
        .item_for_app(None, &ep.id)
        .unwrap()
        .unwrap()
        .get("watch")
        .is_none());
    let cw = lib.continue_watching_for_app("pat", 10).unwrap();
    assert_eq!(cw.len(), 1);
    assert_eq!(cw[0].s("id"), ep.id);
    assert!(lib.item_for_app(Some("pat"), "nope").unwrap().is_none());
    assert!(matches!(
        lib.report_progress("pat", &on_disk.id, &progress(1, 1, 0.0)),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_local_film_and_its_torbox_copy_share_a_title_not_an_edition() {
    let dir = TempDir::new("hybrid");
    let root = dir.0.join("lib");
    touch(&root, "Movies/Copper Sky (2022)/Copper Sky (2022).mkv");
    let lib = Library::open_in_memory().unwrap();
    sync(&lib, &root);
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let films = lib.titles(TitleKind::Movie).unwrap();
    assert_eq!(films.len(), 1);
    assert_eq!(lib.editions(&films[0].id).unwrap().len(), 2);
    // One grid item, shown from the library.
    let movies = lib.shelf(None, TitleKind::Movie).unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(
        movies[0].s("id"),
        path_id("Movies/Copper Sky (2022)/Copper Sky (2022).mkv")
    );
    assert_eq!(movies[0].s("source"), "local");
    // The TorBox copy's own id still plays that exact file.
    let tb = lib.item_for_app(None, "tb_501_0").unwrap().unwrap();
    assert_eq!(tb.s("source"), "torbox");
    assert!(tb.s("id").starts_with("cloud_"));
    // Playing the TorBox edition makes it the one this profile sees.
    lib.report_progress("pat", "tb_501_0", &progress(900_000, 7_000_000, 0.0))
        .unwrap();
    let movies = lib.shelf(Some("pat"), TitleKind::Movie).unwrap();
    assert_eq!(movies[0].s("source"), "torbox");
    assert_eq!(movies[0].get("watch").unwrap().n("pos") as i64, 900_000);
}

#[test]
fn edition_labels_from_names() {
    assert_eq!(
        edition_label("Film.2019.Directors.Cut.2160p.mkv"),
        "Director's Cut"
    );
    assert_eq!(
        edition_label("Film (2019) Director's Cut.mkv"),
        "Director's Cut"
    );
    assert_eq!(edition_label("Film.2019.EXTENDED.1080p.mkv"), "Extended");
    assert_eq!(edition_label("Film.2019.IMAX.2160p.mkv"), "IMAX");
    assert_eq!(edition_label("Film.2019.2160p.WEB-DL.mkv"), "Default");
}

#[test]
fn concurrent_callers_share_one_connection() {
    let lib = std::sync::Arc::new(Library::open_in_memory().unwrap());
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let ed = lib.editions(&film.id).unwrap().remove(0).id;
    let threads: Vec<_> = (0..8)
        .map(|n| {
            let lib = lib.clone();
            let ed = ed.clone();
            std::thread::spawn(move || {
                for k in 0..25 {
                    let r = Report {
                        order: Some((format!("dev{n}"), k)),
                        ..progress(100_000 + k * 1000, 7_000_000, 0.0)
                    };
                    report(&lib, &format!("p{n}"), &ed, &r);
                    lib.shelf(Some(&format!("p{n}")), TitleKind::Movie).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    for n in 0..8 {
        let s = lib.watch_state(&format!("p{n}"), &ed).unwrap().unwrap();
        assert_eq!(s.pos_ms, 124_000);
    }
}

#[test]
fn a_film_deleted_from_torbox_leaves_no_ghost_of_its_cached_part() {
    let lib = Library::open_in_memory().unwrap();
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let file = sole_file(&lib, &film.id);
    lib.upsert_sparse_cache(&file.id, "cache/copper", 4 * GB as i64)
        .unwrap();

    let removed = lib.prune_torbox_torrent(501).unwrap();
    assert!(removed.contains(&file.id));
    assert!(lib.titles(TitleKind::Movie).unwrap().is_empty());
    // A player that still had it open says what it holds, too late.
    assert!(lib
        .upsert_sparse_cache(&file.id, "cache/copper", 1)
        .is_err());

    // One that is in the library too stays, without the cached part.
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let file = sole_file(&lib, &film.id);
    lib.upsert_sparse_cache(&file.id, "cache/copper", 4 * GB as i64)
        .unwrap();
    let rel = "Movies/Copper Sky (2022)/Copper Sky (2022).mkv";
    lib.promote_file_to_local_permanent(&file.id, &format!("/srv/media/{rel}"), rel)
        .unwrap();
    assert!(lib.prune_torbox_torrent(501).unwrap().is_empty());
    lib.upsert_sparse_cache(&file.id, "cache/copper", 4 * GB as i64)
        .unwrap();
    let kinds: Vec<_> = lib.locations(&file.id).unwrap();
    let kinds: Vec<_> = kinds.iter().map(|l| l.kind).collect();
    assert_eq!(kinds, [StorageKind::LocalPermanent]);
}

#[test]
fn every_playable_copy_of_a_film_is_listed_heaviest_first() {
    let lib = Library::open_in_memory().unwrap();
    let hd = "1111111111111111111111111111111111111111";
    let uhd = "2222222222222222222222222222222222222222";
    let cloud = |with_hd: bool| {
        let mut all = vec![torrent(
            12,
            uhd,
            "Iron Meadow 2019 2160p",
            &[(0, "Iron.Meadow.2019.2160p.WEB-DL.mkv", 24 * GB)],
        )];
        if with_hd {
            let file = (0, "Iron.Meadow.2019.1080p.WEB-DL.mkv", 4 * GB);
            all.push(torrent(11, hd, "Iron Meadow 2019 1080p", &[file]));
        }
        all
    };
    lib.sync_torbox_torrents(&cloud(true), &HashMap::new())
        .unwrap();
    let light = lib.by_app_id("tb_11_0").unwrap().unwrap().title;
    let heavy = lib.by_app_id("tb_12_0").unwrap().unwrap().title;
    assert_eq!(light.id, heavy.id);

    let copies = lib.copies_for_app(Some("pat"), "tb_11_0").unwrap();
    let sizes: Vec<_> = copies.iter().map(|c| c.n("size") as u64).collect();
    assert_eq!(sizes, [24 * GB, 4 * GB]);
    let asked: Vec<_> = copies.iter().map(|c| c.get("asked").is_some()).collect();
    assert_eq!(asked, [false, true]);
    // Each is asked for, and played, by an id of its own.
    for c in &copies {
        let same = lib.by_app_id(c.s("id")).unwrap().unwrap();
        assert_eq!(same.file.unwrap().size_bytes as f64, c.n("size"));
    }

    lib.sync_torbox_torrents(&cloud(false), &HashMap::new())
        .unwrap();
    assert_eq!(lib.copies_for_app(None, "tb_12_0").unwrap().len(), 1);
    assert!(lib.copies_for_app(None, "nothing").unwrap().is_empty());
}

#[test]
fn another_copy_goes_on_where_the_deleted_one_stopped() {
    let lib = Library::open_in_memory().unwrap();
    let release = |id, hash: &str, name: &str| torrent(id, hash, name, &[(0, name, 20 * GB)]);
    let old = release(
        11,
        "1111111111111111111111111111111111111111",
        "Iron.Meadow.2019.IMAX.2160p.WEB-DL.mkv",
    );
    let new = release(
        12,
        "2222222222222222222222222222222222222222",
        "Iron.Meadow.2019.2160p.Remux.mkv",
    );
    let sync = |list: &[_]| lib.sync_torbox_torrents(list, &HashMap::new()).unwrap();
    let pos = |v: &Value| v.get("watch").map(|w| w.n("pos") as i64);
    sync(std::slice::from_ref(&old));
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let old_id = lib.app_id_of(Some("pat"), &film.id).unwrap();
    lib.report_progress("pat", &old_id, &progress(500_000, 9_000_000, 1000.0))
        .unwrap();

    // Both are there for a moment: either would go on from the same place.
    sync(&[old, new.clone()]);
    let copies = lib.copies_for_app(Some("pat"), &old_id).unwrap();
    assert_eq!(copies.len(), 2);
    assert!(copies.iter().all(|c| pos(c) == Some(500_000)));

    let old_file = lib.by_app_id(&old_id).unwrap().unwrap().file.unwrap();
    lib.prune_torbox_torrent(11).unwrap();
    assert!(lib.get_file(&old_file.id).unwrap().is_none());
    sync(&[new]);
    let new_id = lib.app_id_of(Some("pat"), &film.id).unwrap();
    assert_ne!(new_id, old_id);
    let shelf = lib.shelf(Some("pat"), TitleKind::Movie).unwrap();
    assert_eq!(
        (shelf[0].s("id"), pos(&shelf[0])),
        (&*new_id, Some(500_000))
    );
    let cw = lib.continue_watching_for_app("pat", 10).unwrap();
    assert_eq!((cw[0].s("id"), pos(&cw[0])), (&*new_id, Some(500_000)));
    // A page still open on the old copy finds the new one.
    let page = lib.item_for_app(Some("pat"), &old_id).unwrap().unwrap();
    assert_eq!((page.s("id"), pos(&page)), (&*new_id, Some(500_000)));

    // A player that still has the old one open plays the new one, and its place counts.
    assert_eq!(lib.other_copy(&old_id).unwrap(), Some(new_id.clone()));
    assert_eq!(lib.other_copy(&new_id).unwrap(), None);
    lib.report_progress("pat", &old_id, &progress(600_000, 9_000_000, 1500.0))
        .unwrap();
    let page = lib.item_for_app(Some("pat"), &new_id).unwrap().unwrap();
    assert_eq!(pos(&page), Some(600_000));

    // From here on the new copy says where it is.
    lib.report_progress("pat", &new_id, &progress(700_000, 9_000_000, 2000.0))
        .unwrap();
    let page = lib.item_for_app(Some("pat"), &new_id).unwrap().unwrap();
    assert_eq!(pos(&page), Some(700_000));
    assert!(pos(&lib.item_for_app(Some("sam"), &new_id).unwrap().unwrap()).is_none());

    // With no copy left, the old id is a deleted film's.
    lib.prune_torbox_torrent(12).unwrap();
    assert!(lib.item_for_app(Some("pat"), &old_id).unwrap().is_none());
    assert_eq!(lib.other_copy(&old_id).unwrap(), None);
    assert!(lib.continue_watching("pat", 10).unwrap().is_empty());
}

#[test]
fn a_title_taken_off_the_list_keeps_where_people_are_in_it() {
    let lib = Library::open_in_memory().unwrap();
    let release = |id, hash: &str| {
        let name = "Iron Meadow 2019 2160p";
        torrent(
            id,
            hash,
            name,
            &[(0, "Iron.Meadow.2019.2160p.mkv", 20 * GB)],
        )
    };
    let sync = |list: &[_]| lib.sync_torbox_torrents(list, &HashMap::new()).unwrap();
    let listed = || lib.titles_for_manager(None).unwrap().len();
    let one = "1111111111111111111111111111111111111111";
    sync(&[release(11, one)]);
    assert_eq!(lib.at_torbox_since(i64::MAX).unwrap().len(), 1);
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let edition = lib.editions(&film.id).unwrap().remove(0);
    let file = lib.files(&edition.id).unwrap().remove(0);
    let old_id = format!("tb_{}_{}", 11, 0);
    lib.report_progress("default", &old_id, &progress(600_000, 6_000_000, 1000.0))
        .unwrap();

    // Gone from TorBox's own site, then taken off the list.
    sync(&[]);
    assert!(lib.at_torbox_since(i64::MAX).unwrap().is_empty());
    assert_eq!(lib.at_torbox_since(0).unwrap(), [file.identity_key]);
    assert_eq!(listed(), 1);
    lib.let_go(&[], &[film.id]).unwrap();
    assert_eq!(listed(), 0);
    sync(&[]);
    assert_eq!(listed(), 0);

    // Another release of it: back on the list, and it goes on where it was.
    sync(&[release(12, "2222222222222222222222222222222222222222")]);
    assert_eq!(listed(), 1);
    let back = lib.latest_progress("tb_12_0").unwrap().unwrap();
    assert_eq!((back.pos_ms, back.edition_id), (600_000, edition.id));

    // Nobody watched this one: nothing of it stays.
    let lib = Library::open_in_memory().unwrap();
    let sync = |list: &[_]| lib.sync_torbox_torrents(list, &HashMap::new()).unwrap();
    sync(&[release(11, one)]);
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    sync(&[]);
    lib.let_go(&[], &[film.id]).unwrap();
    assert!(lib.titles(TitleKind::Movie).unwrap().is_empty());
}

#[test]
fn what_is_found_out_about_a_file_shows_at_once_and_stays() {
    let dir = TempDir::new("found-out");
    let root = dir.0.join("lib");
    let film = "Movies/Copper Sky (2022)/Copper Sky (2022).mkv";
    let episode = "TV Shows/Lantern Bay/Season 01/Lantern Bay - S01E01.mkv";
    touch(&root, film);
    touch(&root, episode);
    let lib = Library::open_in_memory().unwrap();
    sync(&lib, &root);
    let details = |json: &str| Details {
        info: shared::json::parse(json).unwrap(),
        version: media_info::MI_VERSION,
        shape_version: media_info::AR_VERSION,
    };
    let known = r#"{"dur":3600,"ar":2.39,"chapters":[{"start":5,"end":65,"title":"Intro"}]}"#;
    let heard = Heard {
        peers: 3,
        intro: Some((10.0, 70.0)),
        credits: Some((3500.0, 3600.0)),
    };
    for v in lib.local_videos().unwrap() {
        lib.save_details(&v.file_id, &details(known)).unwrap();
        lib.save_heard(&v.file_id, &heard).unwrap();
    }
    let edition = |rel: &str| {
        let found = lib.by_app_id(&path_id(rel)).unwrap().unwrap();
        found.edition.unwrap()
    };
    for _ in 0..2 {
        let e = edition(episode);
        assert_eq!(e.duration_ms, Some(3_600_000));
        assert_eq!(e.intro, Some((5.0, 65.0)), "its own chapter wins");
        assert_eq!(e.credits, Some((3500.0, 3600.0)), "heard");
        assert_eq!(edition(film).credits, None, "films aren't listened to");
        // Reading the folder again changes nothing.
        sync(&lib, &root);
    }

    // A shape measured in an older way isn't shown until it is measured again.
    let video = lib.local_videos().unwrap().remove(0);
    let older = Details {
        shape_version: media_info::AR_VERSION - 1,
        ..details(known)
    };
    lib.save_details(&video.file_id, &older).unwrap();
    sync(&lib, &root);
    let now = lib.local_videos().unwrap().remove(0).details.unwrap();
    assert!(now.info.get("ar").is_none() && now.info.n("dur") == 3600.0);

    // Another video in its place starts from nothing.
    std::fs::write(root.join(episode), [1u8; 80]).unwrap();
    sync(&lib, &root);
    let e = edition(episode);
    assert_eq!((e.intro, e.credits, e.duration_ms), (None, None, None));
}

#[test]
fn what_a_copy_here_says_goes_before_what_torboxs_says() {
    let dir = TempDir::new("copy-says");
    let root = dir.0.join("lib");
    let rel = "Movies/Copper Sky (2022)/Copper Sky (2022).mkv";
    touch(&root, rel);
    let lib = Library::open_in_memory().unwrap();
    sync(&lib, &root);
    let id = lib.local_videos().unwrap().remove(0).file_id;
    let kept = Details {
        info: dur_hint(3600.0).mediainfo.unwrap(),
        version: media_info::MI_VERSION,
        shape_version: 0,
    };
    lib.save_details(&id, &kept).unwrap();
    let facts = FileFacts {
        filename: "x.mkv".into(),
        size_bytes: 64,
        duration_ms: Some(1),
        mediainfo: dur_hint(0.001).mediainfo,
        ..FileFacts::default()
    };
    update_file_facts(&lib.lock(), &id, &facts).unwrap();
    let file = lib.get_file(&id).unwrap().unwrap();
    assert_eq!(file.mediainfo, Some(kept.info));
    assert_eq!(file.duration_ms, Some(3_600_000));
}

#[test]
fn a_show_that_was_taken_for_a_film_gets_its_own_name_back() {
    let lib = Library::open_in_memory().unwrap();
    let hash = "4444444444444444444444444444444444444444";
    let name = "Harbour.Lights.S05.1080p";
    let season = [torrent(
        14,
        hash,
        name,
        &[(1, "Harbour.Lights.S05E01.mkv", GB)],
    )];
    let sync = |title: &str, id: i64, version: i64| {
        let mut told = Value::obj();
        told.push("title", title);
        told.push("v", version);
        let hint = TitleHint {
            title: Some(title.into()),
            year: 2020,
            tmdb_id: Some(id),
            metadata: Some(told),
            ..TitleHint::default()
        };
        let hints = HashMap::from([(hash.to_string(), hint)]);
        lib.sync_torbox_torrents(&season, &hints).unwrap();
        let shows = lib.titles(TitleKind::Show).unwrap();
        assert_eq!(shows.len(), 1);
        (shows[0].title.clone(), shows[0].tmdb_id)
    };
    // The film with the show's number, as TMDB's films were asked for it.
    assert_eq!(sync("Some Film", 77, 5), ("Some Film".into(), Some(77)));
    let right = ("Harbour Lights".to_string(), Some(78));
    assert_eq!(sync("Harbour Lights", 78, 6), right);
    // Once it is a show's, another answer doesn't change it.
    assert_eq!(sync("Another Show", 79, 6), right);
}
