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

#[test]
fn link_only_placement_handles_films_packs_extras_and_conflicts() {
    assert_eq!(
        url_name("magnet:?xt=urn:btih:abc&dn=Dark.S02.1080p&tr=udp"),
        "Dark.S02.1080p"
    );

    // Movie with subtitles + sample + extras imports cleanly.
    let t = Tmp::new("film");
    let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
    t.put("inc/Dune.Part.Two.2024.2160p.WEB-DL.mkv", 4000);
    t.put("inc/Dune.Part.Two.2024.2160p.WEB-DL.en.srt", 10);
    t.put("inc/Trailer.mkv", 400);
    t.put("inc/sample.mkv", 100);
    let (placed, job) =
        place_downloaded_as(&root, &inc, &auto_job("https://example.com/x")).unwrap();
    assert_eq!(
        (job.kind.as_str(), job.title.as_str(), job.year),
        ("movie", "Dune Part Two", 2024)
    );
    assert!(placed.contains(&"Movies/Dune Part Two (2024)/Dune Part Two (2024).mkv".into()));
    assert!(root
        .join("Movies/Dune Part Two (2024)/Dune Part Two (2024).en.srt")
        .is_file());

    // Season pack joins existing show folder; duplicate episodes refuse without moving.
    let t2 = Tmp::new("pack");
    let (r2, i2) = (t2.0.join("lib"), t2.0.join("inc"));
    t2.put(
        "lib/TV Shows/Severance (2022)/Season 01/Severance - S01E01.mkv",
        10,
    );
    t2.put("inc/Severance.S02E01.mkv", 2000);
    t2.put("inc/Severance.S02E02.mkv", 2100);
    let (placed, job) = place_downloaded_as(
        &r2,
        &i2,
        &auto_job("magnet:?xt=urn:btih:x&dn=Severance.S02.1080p.WEB"),
    )
    .unwrap();
    assert_eq!(
        (job.kind.as_str(), job.title.as_str(), placed.len()),
        ("show", "Severance (2022)", 2)
    );

    let t3 = Tmp::new("conflict");
    t3.put("inc/Forest.S01E01.A.mkv", 32);
    t3.put("inc/Forest.S01E01.B.mkv", 32);
    assert!(place_downloaded_as(
        &t3.0.join("lib"),
        &t3.0.join("inc"),
        &auto_job("https://example.com/x")
    )
    .is_err());
    assert!(!t3.0.join("lib").exists());
}

#[test]
fn archive_listing_rejects_traversal_absolute_and_symlinks() {
    let ok =
        "Path = /srv/media/.incoming/j/a.zip\n----------\nPath = Show/S01E01.mkv\nAttributes = \n";
    assert!(validate_7z_slt_listing(ok).is_ok());
    assert!(validate_7z_slt_listing("----------\nPath = ../evil.mkv\n").is_err());
    assert!(validate_7z_slt_listing("----------\nPath = /etc/passwd\n").is_err());
    assert!(validate_7z_slt_listing("----------\nPath = link.mkv\nAttributes = L\n").is_err());
}

#[test]
fn malformed_jobs_file_is_never_overwritten() {
    let t = Tmp::new("damaged");
    let path = t.0.join("jobs.json");
    std::fs::write(&path, "{").unwrap();
    let ingest = Ingest::new(
        t.0.clone(),
        Some(&t.0),
        Some(Aria2::new("http://127.0.0.1:1/jsonrpc", "")),
        Arc::new(Events::load(None)),
    );
    assert!(ingest.load_error().is_some());
    assert_eq!(ingest.clear_finished().unwrap_err().0, 503);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
}
