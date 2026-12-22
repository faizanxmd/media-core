//! Restore the actual backup without starting a server.
use crate::util::Library;
use rusqlite::Connection;
use server::{doors::auth::Auth, library::folder::path_id, library::Report, App};
use shared::json::Value;
use std::{fs, path::Path, process::Command};

#[test]
fn restore_committed_progress_and_device_access_during_a_write(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Library::new();
    let rel = "Movies/Night Train (2021)/Night Train (2021).mkv";
    fixture.add("clip.mkv", rel);
    let id = path_id(rel);
    let rel = "Movies/Copper Sky (2022)/Copper Sky (2022).mkv";
    fixture.add("clip.mkv", rel);
    let id2 = path_id(rel);
    let source = fixture.dir.join("source");
    let data = source.join("data");
    let config = source.join("config");
    let restore = fixture.dir.join("restore");
    fs::create_dir_all(&data)?;
    fs::create_dir(&config)?;
    fs::create_dir(&restore)?;
    let open = |home: &Path| {
        let auth = Auth::new(None, Some(home.join("config/devices.json")), false);
        let state = Some(home.join("data"));
        App::new(&fixture.root, state, auth, "Test".into(), None)
    };

    // Old progress comes in at each start. After a restore it must not undo anything newer.
    let old = format!(r#"{{"{id}":{{"pos":45000,"dur":600000,"watched":false,"at":1700000000}}}}"#);
    fs::write(data.join("watch.json"), old)?;
    let app = open(&source);
    let lib = &app.library;
    let edition = |app: &App, id: &str| {
        app.library
            .by_app_id(id)
            .unwrap()
            .unwrap()
            .edition
            .unwrap()
            .id
    };
    let (first, other) = (edition(&app, &id), edition(&app, &id2));
    let guest = app.profiles.create("Sam").unwrap();
    let profiles = app.profiles.list();
    assert_eq!(lib.watch_state("default", &first)?.unwrap().pos_ms, 45_000);
    let mut settings = Value::obj();
    settings.push("diagnostics", false);
    app.journal.book.change(&settings)?;
    let (key, _) = app.auth.add_device("Lounge", "tv", "player")?;
    let (old, device) = app.auth.add_device("Old", "tv", "player")?;
    assert!(app.auth.revoke_device(&device.id)?);

    let mut writer = Connection::open(data.join("v2/library.db"))?;
    writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    let positions = [
        ("default", &id, &first, 90_000),
        (guest.id.as_str(), &id, &first, 120_000),
        (guest.id.as_str(), &id2, &other, 150_000),
    ];
    for (profile, id, _, pos_ms) in positions {
        let report = Report {
            pos_ms,
            dur_ms: 600_000,
            ..Report::default()
        };
        lib.report_progress(profile, id, &report)?;
    }
    // Include committed WAL records but exclude the transaction open during backup.
    assert!(fs::metadata(data.join("v2/library.db-wal"))?.len() > 32);
    let tx = writer.transaction()?;
    assert_eq!(tx.execute("UPDATE watch_state SET pos_ms = 200000", [])?, 3);
    let result = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/backup.py"))
        .arg("--state")
        .arg(&data)
        .arg("--config")
        .arg(config)
        .output()?;
    assert!(result.status.success(), "{result:?}");
    tx.commit()?;
    assert_eq!(lib.watch_state("default", &first)?.unwrap().pos_ms, 200_000);
    drop(app);

    let archive = fs::read_dir(data.join("backups/state"))?
        .next()
        .unwrap()?
        .path();
    let unpack = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .current_dir(&restore)
        .status()?;
    assert!(unpack.success());
    assert!(!restore.join("data/v2/journal.db").exists());
    assert!(!restore.join("data/v2/library.db-wal").exists());
    assert!(restore.join("data/watch.json").is_file());
    let app = open(&restore);
    assert_eq!(app.profiles.list(), profiles);
    assert_eq!(edition(&app, &id), first);
    for (profile, _, edition, expected) in positions {
        let state = app.library.watch_state(profile, edition)?.unwrap();
        assert_eq!(state.pos_ms, expected);
    }
    assert!(!app.journal.book.settings().diagnostics);
    let peer = "10.0.0.2".parse()?;
    assert!(app.auth.check(&format!("Bearer {key}"), peer).is_some());
    assert!(app.auth.check(&format!("Bearer {old}"), peer).is_none());
    Ok(())
}
