use super::*;
use crate::catalog::{path_id, Catalog};
use crate::json::JsonExt;
use crate::json::Value;
use crate::torbox::{Torrent, TorrentFile};
use std::collections::HashMap;
use std::path::PathBuf;

const GB: u64 = 1_000_000_000;
const FILM_HASH: &str = "AAAA1111BBBB2222CCCC3333DDDD4444EEEE5555";
const PACK_HASH: &str = "ffff0000ffff0000ffff0000ffff0000ffff0000";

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

fn progress(pos_ms: i64, dur_ms: i64, at: f64) -> Report {
    Report {
        pos_ms,
        dur_ms,
        at,
        ..Report::default()
    }
}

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
fn torbox_sync_survives_removal_and_readd_with_a_new_torrent_id() {
    let lib = Library::open_in_memory().unwrap();
    let mut hints = HashMap::new();
    let mut info = Value::obj();
    info.push("dur", 7_000.0);
    hints.insert(
        FILM_HASH.to_ascii_lowercase(),
        TitleHint {
            tmdb_id: Some(9001),
            mediainfo: Some(info),
            ..TitleHint::default()
        },
    );
    let r = lib
        .sync_torbox_torrents(&cloud_torrents(501), &hints)
        .unwrap();
    assert_eq!((r.files_created, r.titles_created), (3, 5));

    let key = format!("torbox:{}:0:{}", FILM_HASH.to_ascii_lowercase(), 18 * GB);
    let film_file = lib.file_by_identity(&key).unwrap().unwrap();
    assert_eq!(film_file.duration_ms, Some(7_000_000));
    let legacy = lib.resolve_v1_id("tb_501_0").unwrap().unwrap();
    let film_v1 = lib.v1_id_of(Some("pat"), &legacy.title.id).unwrap();
    lib.report_progress_v1("pat", &film_v1, &progress(1_800_000, 7_000_000, 0.0))
        .unwrap();
    lib.set_thumb_count(&film_file.id, 120).unwrap();

    let r = lib.sync_torbox_torrents(&[], &HashMap::new()).unwrap();
    assert_eq!(r.marked_unavailable, 3);
    assert!(lib.v1_movies(Some("pat")).unwrap().is_empty());

    let r = lib
        .sync_torbox_torrents(&cloud_torrents(777), &HashMap::new())
        .unwrap();
    assert_eq!((r.files_created, r.titles_created), (0, 0));
    let again = lib.file_by_identity(&key).unwrap().unwrap();
    assert_eq!((again.id, again.thumb_count), (film_file.id, 120));
    assert_eq!(
        lib.continue_watching("pat", 10).unwrap()[0]
            .state
            .as_ref()
            .unwrap()
            .pos_ms,
        1_800_000
    );
    assert_eq!(
        find(&lib.v1_movies(Some("pat")).unwrap(), &film_v1).n("torrent_id") as u64,
        777
    );
}

#[test]
fn promoting_a_torbox_file_keeps_file_edition_thumbs_and_progress() {
    let lib = Library::open_in_memory().unwrap();
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let file = sole_file(&lib, &film.id);
    let cloud_id = lib.v1_id_of(None, &film.id).unwrap();
    lib.report_file_progress("pat", &file.id, &progress(2_000_000, 7_000_000, 0.0))
        .unwrap();
    lib.set_thumb_count(&file.id, 80).unwrap();
    lib.upsert_sparse_cache(&file.id, "cache/copper", 4 * GB as i64)
        .unwrap();

    let rel = "Movies/Copper Sky (2022)/Copper Sky (2022).mkv";
    lib.promote_file_to_local_permanent(&file.id, &format!("/srv/media/{rel}"), rel)
        .unwrap();
    let best = lib.best_storage_for_file(&file.id).unwrap().unwrap();
    assert_eq!(best.primary.kind, StorageKind::LocalPermanent);
    let r = lib.resolve_v1_id(&path_id(rel)).unwrap().unwrap();
    assert_eq!(r.file.unwrap().id, file.id);
    assert_eq!(lib.v1_id_of(None, &film.id).unwrap(), cloud_id);
    assert_eq!(
        lib.watch_state("pat", &file.edition_id)
            .unwrap()
            .unwrap()
            .pos_ms,
        2_000_000
    );
    lib.sync_torbox_torrents(&[], &HashMap::new()).unwrap();
    assert!(lib.is_available(&film.id).unwrap());
}

#[test]
fn watch_rules_profiles_and_stale_offline_reports() {
    let lib = Library::open_in_memory().unwrap();
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let film = lib.titles(TitleKind::Movie).unwrap().remove(0);
    let ed = lib.editions(&film.id).unwrap().remove(0).id;
    let now = crate::watch::now();

    let tv = |seq: i64, pos: i64, at: f64| Report {
        order: Some(("tv-1".into(), seq)),
        ..progress(pos, 7_000_000, at)
    };
    lib.report_progress("pat", &ed, &tv(1, 1_000_000, now - 60.0))
        .unwrap();
    lib.report_progress("pat", &ed, &tv(3, 3_000_000, now - 30.0))
        .unwrap();
    assert_eq!(
        lib.report_progress("pat", &ed, &tv(2, 2_000_000, now - 20.0))
            .unwrap()
            .pos_ms,
        3_000_000
    );
    let phone = Report {
        order: Some(("phone-9".into(), 1)),
        ..progress(500_000, 7_000_000, now - 86_400.0)
    };
    assert_eq!(
        lib.report_progress("pat", &ed, &phone).unwrap().pos_ms,
        3_000_000
    );
    assert!(lib.watch_state("sam", &ed).unwrap().is_none());

    let s = lib
        .report_progress("pat", &ed, &tv(4, 6_400_000, now - 10.0))
        .unwrap();
    assert!(s.watched && s.pos_ms == 0 && s.plays == 1);
    lib.set_title_watched("pat", &film.id, false).unwrap();
    assert!(!lib.watch_state("pat", &ed).unwrap().unwrap().watched);
}

#[test]
fn a_local_film_and_its_torbox_copy_share_a_title_not_an_edition() {
    let dir = TempDir::new("hybrid");
    let root = dir.0.join("lib");
    touch(&root, "Movies/Copper Sky (2022)/Copper Sky (2022).mkv");
    let lib = Library::open_in_memory().unwrap();
    lib.sync_local_catalog(&Catalog::scan(&root, None)).unwrap();
    lib.sync_torbox_torrents(&cloud_torrents(501), &HashMap::new())
        .unwrap();
    let films = lib.titles(TitleKind::Movie).unwrap();
    assert_eq!(films.len(), 1);
    assert_eq!(lib.editions(&films[0].id).unwrap().len(), 2);
    assert_eq!(lib.v1_movies(None).unwrap()[0].s("source"), "local");
    lib.report_progress_v1("pat", "tb_501_0", &progress(900_000, 7_000_000, 0.0))
        .unwrap();
    let movies = lib.v1_movies(Some("pat")).unwrap();
    assert_eq!(movies[0].s("source"), "torbox");
    assert_eq!(movies[0].get("watch").unwrap().n("pos") as i64, 900_000);
}

#[test]
fn cloud_warm_targets_orders_in_progress_then_new_and_skips_local_and_watched() {
    let lib = Library::open_in_memory().unwrap();
    let ts = vec![
        torrent(
            601,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "Alpha Film (2024)",
            &[(0, "Alpha.Film.2024.2160p.mkv", 10 * GB)],
        ),
        torrent(
            602,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "Beta Film (2024)",
            &[(0, "Beta.Film.2024.2160p.mkv", 10 * GB)],
        ),
        torrent(
            603,
            "cccccccccccccccccccccccccccccccccccccccc",
            "Gamma Film (2024)",
            &[(0, "Gamma.Film.2024.2160p.mkv", 10 * GB)],
        ),
    ];
    lib.sync_torbox_torrents(&ts, &HashMap::new()).unwrap();
    let mut movies = lib.titles(TitleKind::Movie).unwrap();
    movies.sort_by(|a, b| a.title.cmp(&b.title));
    let ed_of = |i: usize| lib.editions(&movies[i].id).unwrap().remove(0).id;
    let file_of = |i: usize| lib.files(&ed_of(i)).unwrap().remove(0).id;

    let now = crate::watch::now();
    lib.report_progress(
        "pat",
        &ed_of(0),
        &Report {
            ended: true,
            ..progress(0, 7_000_000, now - 100.0)
        },
    )
    .unwrap();
    lib.report_progress("pat", &ed_of(1), &progress(1_200_000, 7_000_000, now))
        .unwrap();

    let jobs = lib.cloud_warm_targets(6).unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert_eq!(
        (jobs[0].file_id.as_str(), jobs[0].resume_ms),
        (file_of(1).as_str(), 1_200_000)
    );
    assert_eq!(
        (jobs[1].file_id.as_str(), jobs[1].resume_ms),
        (file_of(2).as_str(), 0)
    );
}
