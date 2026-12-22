use super::*;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "core-engine-ingest-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn put(&self, rel: &str, bytes: usize) {
        let f = self.0.join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, vec![0u8; bytes]).unwrap();
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn auto_job(url: &str) -> Job {
    Job {
        id: "j_test".into(),
        url: url.into(),
        kind: "auto".into(),
        title: "Download".into(),
        year: 0,
        season: 0,
        episode: 0,
        gid: String::new(),
        state: "placing".into(),
        total_bytes: 0,
        done_bytes: 0,
        speed_bps: 0,
        error: String::new(),
        placed: Vec::new(),
        created: 0,
        updated: 0,
        source: String::new(),
    }
}

// Loopback RPC with explicit response ordering, independent of a running downloader.
struct Rpc(std::net::TcpListener);
impl Rpc {
    fn new() -> Self {
        Self(std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap())
    }
    fn filing(&self, t: &Tmp) -> Filing {
        let url = format!("http://{}/jsonrpc", self.0.local_addr().unwrap());
        Filing::new(
            t.0.clone(),
            Some(&t.0),
            Some(Aria2::new(url, "")),
            Arc::new(Events::load(None)),
        )
    }
    fn recv(&self, method: &str) -> (std::net::TcpStream, Value) {
        use std::io::{BufRead, BufReader, Read};
        use std::time::{Duration, Instant};
        self.0.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let sock = loop {
            if let Ok((s, _)) = self.0.accept() {
                break s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "missing RPC {method}"
            );
            std::thread::sleep(Duration::from_millis(2));
        };
        sock.set_nonblocking(false).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let mut reader = BufReader::new(&sock);
        let mut len = 0;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some(n) = line.strip_prefix("Content-Length: ") {
                len = n.parse().unwrap();
            }
        }
        let mut data = vec![0; len];
        reader.read_exact(&mut data).unwrap();
        let req = json::parse(std::str::from_utf8(&data).unwrap()).unwrap();
        assert_eq!(req.s("method"), format!("aria2.{method}"));
        (sock, req)
    }
    fn reply(mut s: std::net::TcpStream, body: &str) {
        use std::io::Write;
        write!(
            s,
            "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }
}

fn seed(filing: &Filing, state: &str) {
    let mut job = auto_job("https://example.com/forest.mkv");
    job.gid = "123456789abcdef0".into();
    job.state = state.into();
    filing.lock().jobs.push(job);
}

#[test]
fn late_status_cannot_revive_a_cancelled_download() {
    for status in ["complete", "active"] {
        let t = Tmp::new("cancel");
        let rpc = Rpc::new();
        let filing = rpc.filing(&t);
        seed(&filing, "downloading");
        t.put(".incoming/j_test/forest.mkv", 32);
        std::thread::scope(|scope| {
            let poll = scope.spawn(|| filing.poll_once());
            let (late, _) = rpc.recv("tellStatus");
            let cancel = scope.spawn(|| filing.action("j_test", "cancel"));
            Rpc::reply(rpc.recv("forceRemove").0, r#"{"result":"ok"}"#);
            Rpc::reply(rpc.recv("removeDownloadResult").0, r#"{"result":"ok"}"#);
            assert_eq!(cancel.join().unwrap().unwrap().state, "cancelled");
            Rpc::reply(late, &format!(r#"{{"result":{{"status":"{status}"}}}}"#));
            assert!(!poll.join().unwrap());
        });
        assert_eq!(filing.list()[0].state, "cancelled");
        assert_eq!(rpc.filing(&t).list()[0].state, "cancelled");
        assert!(!t.0.join(".incoming/j_test").exists());
    }
}

#[test]
fn cancellation_requires_downloader_success_and_cannot_interrupt_placement() {
    let t = Tmp::new("keep");
    let rpc = Rpc::new();
    let filing = rpc.filing(&t);
    seed(&filing, "downloading");
    t.put(".incoming/j_test/forest.mkv", 32);
    std::thread::scope(|scope| {
        let cancel = scope.spawn(|| filing.action("j_test", "cancel"));
        Rpc::reply(rpc.recv("forceRemove").0, r#"{"error":{"message":"busy"}}"#);
        assert_eq!(cancel.join().unwrap().unwrap_err().0, 502);
    });
    assert_eq!(filing.list()[0].state, "downloading");
    for state in ["placing", "unpacking", "done", "failed", "cancelled"] {
        filing.lock().jobs[0].state = state.into();
        for act in ["cancel", "pause", "resume"] {
            assert_eq!(filing.action("j_test", act).unwrap_err().0, 409);
        }
    }
    assert!(t.0.join(".incoming/j_test/forest.mkv").exists());
}

#[test]
fn conflicting_episodes_preserve_every_source() {
    let t = Tmp::new("conflict");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    let names = [
        "Forest.S01E01.A.mkv",
        "Forest.S01E01.B.mkv",
        "Forest.S01E02.mkv",
    ];
    for name in names {
        t.put(&format!("inc/{name}"), 32);
    }
    let err = place_downloaded_as(&root, &inc, &auto_job("https://example.com/x")).unwrap_err();
    assert!(err.contains(names[0]) && err.contains(names[1]), "{err}");
    assert!(!root.exists());
    for name in names {
        assert!(inc.join(name).is_file());
    }
}

#[test]
fn multiple_movie_videos_need_review_before_cleanup() {
    let t = Tmp::new("parts");
    t.put("inc/Forest.Part1.mkv", 100);
    t.put("inc/Forest.Part2.mkv", 90);
    let mut job = auto_job("https://example.com/x");
    job.kind = "movie".into();
    assert!(place_downloaded(&t.0.join("lib"), &t.0.join("inc"), &job).is_err());
    assert_eq!(walk_files(&t.0.join("inc")).len(), 2);
}

#[test]
fn link_names() {
    assert_eq!(
        url_name("https://cdn.example.com/files/Arrival.2016.1080p.mkv?token=abc"),
        "Arrival.2016.1080p.mkv"
    );
    assert_eq!(
        url_name("https://example.com/dl/The%20Bear%20S03.zip"),
        "The Bear S03.zip"
    );
    assert_eq!(
        url_name("magnet:?xt=urn:btih:abc&dn=Dark.S02.1080p&tr=udp"),
        "Dark.S02.1080p"
    );
    assert_eq!(url_name("https://example.com"), "");
    assert_eq!(url_name("https://example.com/a%2"), "a%2");
}

#[test]
fn a_link_only_film_is_read_from_its_file() {
    let t = Tmp::new("film");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    t.put(
        "inc/Some.Folder/Dune.Part.Two.2024.2160p.WEB-DL.DV.mkv",
        3000,
    );
    t.put(
        "inc/Some.Folder/Dune.Part.Two.2024.2160p.WEB-DL.DV.en.srt",
        10,
    );
    t.put("inc/Some.Folder/sample.mkv", 100);
    let (placed, job) =
        place_downloaded_as(&root, &inc, &auto_job("https://example.com/x")).unwrap();
    assert_eq!(job.kind, "movie");
    assert_eq!((job.title.as_str(), job.year), ("Dune Part Two", 2024));
    assert!(placed.contains(&"Movies/Dune Part Two (2024)/Dune Part Two (2024).mkv".into()));
    assert!(root
        .join("Movies/Dune Part Two (2024)/Dune Part Two (2024).en.srt")
        .is_file());
}

#[test]
fn a_link_only_season_pack_joins_the_show_already_there() {
    let t = Tmp::new("pack");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    t.put(
        "lib/TV Shows/Severance (2022)/Season 01/Severance - S01E01.mkv",
        10,
    );
    t.put(
        "inc/Severance.S02.1080p.WEB/Severance.S02E01.1080p.WEB.mkv",
        2000,
    );
    t.put(
        "inc/Severance.S02.1080p.WEB/Severance.S02E02.1080p.WEB.mkv",
        2100,
    );
    t.put("inc/Severance.S02.1080p.WEB/Extras Featurette.mkv", 500);
    let (placed, job) = place_downloaded_as(
        &root,
        &inc,
        &auto_job("magnet:?xt=urn:btih:x&dn=Severance.S02.1080p.WEB"),
    )
    .unwrap();
    assert_eq!(
        (job.kind.as_str(), job.title.as_str()),
        ("show", "Severance (2022)")
    );
    let show = root.join("TV Shows/Severance (2022)/Season 02");
    assert!(show.join("Severance (2022) - S02E01.mkv").is_file());
    assert!(show.join("Severance (2022) - S02E02.mkv").is_file());
    assert!(show.join("Extras Featurette.mkv").is_file());
    assert_eq!(placed.len(), 3);
}

#[test]
fn a_link_only_episode_with_a_bare_name_uses_the_link() {
    let t = Tmp::new("ep");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    t.put("inc/video.mkv", 2000);
    let (_, job) = place_downloaded_as(
        &root,
        &inc,
        &auto_job("https://example.com/Fargo.S03E04.720p.mkv"),
    )
    .unwrap();
    assert_eq!((job.kind.as_str(), job.title.as_str()), ("show", "Fargo"));
    // The file's own name has no number: season and episode came from the link.
    assert!(root
        .join("TV Shows/Fargo/Season 03/Fargo - S03E04.mkv")
        .is_file());
}

#[test]
fn ignores_archive_header_path_and_allows_safe_entries() {
    let listing = "\
Listing archive: /srv/media/.incoming/j_123/show.zip

--
Path = /srv/media/.incoming/j_123/show.zip
Type = zip

----------
Path = Show.S01/Show.S01E01.mkv
Folder = -
Attributes =\x20
";
    assert!(validate_7z_slt_listing(listing).is_ok());
}

#[test]
fn rejects_traversal_absolute_and_symlink_entries() {
    let traversal = "----------\nPath = ../evil.mkv\n";
    assert!(validate_7z_slt_listing(traversal).is_err());

    let absolute = "----------\nPath = /etc/passwd\n";
    assert!(validate_7z_slt_listing(absolute).is_err());

    let symlink = "----------\nPath = link.mkv\nAttributes = L\n";
    assert!(validate_7z_slt_listing(symlink).is_err());
}

fn request() -> NewJob {
    NewJob {
        url: "https://example.com/forest.mkv".into(),
        kind: "movie".into(),
        title: "Forest".into(),
        year: 0,
        season: 0,
        episode: 0,
        source: String::new(),
    }
}

#[test]
fn malformed_history_cannot_be_replaced_by_an_empty_queue() {
    for text in [
        "{",
        "{}",
        r#"{"jobs":null}"#,
        r#"{"jobs":[{"id":"x","state":"done"},{}]}"#,
    ] {
        let t = Tmp::new("damaged");
        let path = t.0.join("jobs.json");
        std::fs::write(&path, text).unwrap();
        let rpc = Rpc::new();
        let filing = rpc.filing(&t);
        assert!(filing.load_error().is_some());
        assert_eq!(filing.add_job(request()).unwrap_err().0, 503);
        assert_eq!(filing.clear_finished().unwrap_err().0, 503);
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }
}

#[test]
fn failed_save_prevents_submission_clearing_and_placement() {
    let t = Tmp::new("no-save");
    let rpc = Rpc::new();
    let filing = rpc.filing(&t);
    let path = t.0.join("jobs.json");
    std::fs::create_dir(&path).unwrap();
    assert_eq!(filing.add_job(request()).unwrap_err().0, 500);
    assert!(filing.list().is_empty());
    seed(&filing, "done");
    assert_eq!(filing.clear_finished().unwrap_err().0, 500);
    assert_eq!(filing.list().len(), 1);
    std::fs::remove_dir(&path).unwrap();
    filing.lock().jobs[0].state = "downloading".into();
    t.put(".incoming/j_test/forest.mkv", 32);
    std::thread::scope(|scope| {
        let poll = scope.spawn(|| filing.poll_once());
        let (sock, _) = rpc.recv("tellStatus");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(path).unwrap();
        Rpc::reply(sock, r#"{"result":{"status":"complete"}}"#);
        assert!(!poll.join().unwrap());
    });
    assert!(t.0.join(".incoming/j_test/forest.mkv").exists());
    assert_eq!(filing.list()[0].state, "downloading");
}

#[test]
fn lost_submission_reply_is_reconciled_without_a_second_download() {
    let t = Tmp::new("lost");
    let rpc = Rpc::new();
    let filing = rpc.filing(&t);
    let saved = std::thread::scope(|scope| {
        let add = scope.spawn(|| filing.add_job(request()));
        let (sock, req) = rpc.recv("addUri");
        let saved = rpc.filing(&t).list().remove(0);
        assert_eq!(filing.list()[0].id, saved.id);
        assert!(!filing.poll_once());
        assert_eq!(filing.action(&saved.id, "cancel").unwrap_err().0, 409);
        assert_eq!(saved.gid.len(), 16);
        assert_eq!(req.get("params").unwrap().arr()[1].s("gid"), saved.gid);
        drop(sock);
        assert_eq!(add.join().unwrap().unwrap_err().0, 502);
        saved
    });
    let restarted = rpc.filing(&t);
    assert_eq!(restarted.add_job(request()).unwrap().id, saved.id);
    std::thread::scope(|scope| {
        let poll = scope.spawn(|| restarted.poll_once());
        let (sock, req) = rpc.recv("tellStatus");
        assert_eq!(
            req.get("params").unwrap().arr()[0].str(),
            Some(saved.gid.as_str())
        );
        Rpc::reply(sock, r#"{"result":{"status":"active"}}"#);
        assert!(!poll.join().unwrap());
    });
    assert_eq!(rpc.filing(&t).list()[0].state, "downloading");
}

#[test]
fn restart_does_not_repeat_an_interrupted_move() {
    let t = Tmp::new("restart");
    let rpc = Rpc::new();
    let filing = rpc.filing(&t);
    seed(&filing, "placing");
    filing.save_locked(&filing.list()).unwrap();
    t.put(".incoming/j_test/other.mkv", 12);
    let restarted = rpc.filing(&t);
    assert_eq!(restarted.list()[0].state, "failed");
    assert!(!restarted.poll_once());
    assert!(t.0.join(".incoming/j_test/other.mkv").exists());
}

#[test]
fn accepted_job_survives_a_failed_status_save_and_restart() {
    let t = Tmp::new("accepted");
    let rpc = Rpc::new();
    let filing = rpc.filing(&t);
    let path = t.0.join("jobs.json");
    std::thread::scope(|scope| {
        let add = scope.spawn(|| filing.add_job(request()));
        let (sock, req) = rpc.recv("addUri");
        let gid = req.get("params").unwrap().arr()[1].s("gid");
        Rpc::reply(sock, &format!(r#"{{"result":"{gid}"}}"#));
        assert_eq!(add.join().unwrap().unwrap().gid, gid);
        let poll = scope.spawn(|| filing.poll_once());
        let (sock, _) = rpc.recv("tellStatus");
        std::fs::rename(&path, t.0.join("saved")).unwrap();
        std::fs::create_dir(&path).unwrap();
        Rpc::reply(
            sock,
            r#"{"result":{"status":"error","errorMessage":"interrupted"}}"#,
        );
        assert!(!poll.join().unwrap());
    });
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(t.0.join("saved"), &path).unwrap();
    assert_eq!(rpc.filing(&t).list()[0].state, "queued");
    assert!(!filing.poll_once());
    assert_eq!(rpc.filing(&t).list()[0].state, "failed");
}

#[test]
fn only_a_confirmed_missing_gid_fails_a_queued_job() {
    let t = Tmp::new("missing");
    let rpc = Rpc::new();
    let filing = rpc.filing(&t);
    seed(&filing, "queued");
    for (msg, expected) in [
        ("temporarily unavailable", "queued"),
        ("GID 123456789abcdef0 is not found", "failed"),
    ] {
        std::thread::scope(|scope| {
            let poll = scope.spawn(|| filing.poll_once());
            Rpc::reply(
                rpc.recv("tellStatus").0,
                &format!(r#"{{"error":{{"message":"{msg}"}}}}"#),
            );
            assert!(!poll.join().unwrap());
        });
        assert_eq!(filing.list()[0].state, expected);
    }
}

#[test]
fn cleanup_follows_a_durable_success_only() {
    for conflict in [true, false] {
        let t = Tmp::new("cleanup");
        let rpc = Rpc::new();
        let filing = rpc.filing(&t);
        seed(&filing, "downloading");
        t.put(".incoming/j_test/Forest.S01E01.A.mkv", 32);
        if conflict {
            t.put(".incoming/j_test/Forest.S01E01.B.mkv", 32);
        }
        std::thread::scope(|scope| {
            let poll = scope.spawn(|| {
                let refreshed = std::cell::Cell::new(false);
                let placed = filing.poll_with_refresh(|_, _| {
                    assert_eq!(filing.list()[0].state, "placing");
                    refreshed.set(true);
                });
                assert_eq!(refreshed.get(), placed);
                placed
            });
            Rpc::reply(
                rpc.recv("tellStatus").0,
                r#"{"result":{"status":"complete"}}"#,
            );
            if !conflict {
                let (sock, _) = rpc.recv("removeDownloadResult");
                assert_eq!(rpc.filing(&t).list()[0].state, "done");
                Rpc::reply(sock, r#"{"result":"OK"}"#);
            }
            assert_eq!(poll.join().unwrap(), !conflict);
        });
        if conflict {
            assert_eq!(rpc.filing(&t).list()[0].state, "failed");
            assert_eq!(walk_files(&t.0.join(".incoming/j_test")).len(), 2);
        } else {
            assert!(!t.0.join(".incoming/j_test").exists());
            assert!(t.0.join(&filing.list()[0].placed[0]).is_file());
        }
    }
}

#[test]
fn existing_destination_leaves_the_entire_pack_incoming() {
    let t = Tmp::new("existing");
    let dest = "lib/TV Shows/Forest/Season 01/Forest - S01E02.mkv";
    t.put(dest, 99);
    t.put("inc/Forest.S01E01.mkv", 40);
    t.put("inc/Forest.S01E02.mkv", 32);
    let err = place_downloaded(
        &t.0.join("lib"),
        &t.0.join("inc"),
        &auto_job("https://example.com/x"),
    )
    .unwrap_err();
    assert!(err.contains("destination already exists"), "{err}");
    assert_eq!(std::fs::metadata(t.0.join(dest)).unwrap().len(), 99);
    assert_eq!(walk_files(&t.0.join("inc")).len(), 2);
    assert_eq!(walk_files(&t.0.join("lib")).len(), 1);
}

#[test]
fn movie_with_trailer_and_extras_imports_main_feature() {
    let t = Tmp::new("movie_extras");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    t.put("inc/Dune.2024.2160p.mkv", 4000);
    t.put("inc/Trailer.mkv", 400);
    t.put("inc/Extras/Making.Of.mkv", 2000);
    let mut job = auto_job("https://example.com/x");
    job.kind = "movie".into();
    job.title = "Dune".into();
    job.year = 2024;
    let (placed, _) = place_downloaded_as(&root, &inc, &job).unwrap();
    assert_eq!(placed, vec!["Movies/Dune (2024)/Dune (2024).mkv"]);
    assert!(root.join("Movies/Dune (2024)/Dune (2024).mkv").is_file());
}

#[test]
fn multi_part_movie_in_extraction_folder_still_needs_review() {
    let t = Tmp::new("movie_extraction");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    t.put("inc/Extraction.2020.1080p/CD1.mkv", 1000);
    t.put("inc/Extraction.2020.1080p/CD2.mkv", 950);
    let mut job = auto_job("https://example.com/x");
    job.kind = "movie".into();
    assert!(place_downloaded_as(&root, &inc, &job).is_err());
    assert_eq!(walk_files(&inc).len(), 2);
}
