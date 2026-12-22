//! Taking a release into the TorBox account and the library, and giving one up.

use crate::app::App;
use crate::json::Value;
use crate::torbox::{cache_key, GrabResult, TorBox};
use std::sync::Arc;

/// A release TorBox has ready, and the library title and edition it became ("" until the
/// library has caught up).
pub struct Taken {
    pub file: GrabResult,
    pub title_id: String,
    pub edition_id: String,
}

/// Adds the release `asked` for (`hash`, `filename`, and the `tmdb`, `title` and `year` it
/// is of). `Err` holds the torrent's id when TorBox still has to fetch it.
pub fn take(app: &App, tb: &Arc<TorBox>, asked: &Value) -> Result<Result<Taken, u64>, String> {
    let hash = asked.s("hash");
    let file = tb.grab_hash(hash, asked.s("filename"))?;
    if !file.ready {
        return Ok(Err(file.torrent_id));
    }
    let id = format!("tb_{}_{}", file.torrent_id, file.file_id);
    let title = match asked.s("title") {
        "" => &file.file_name,
        t => t,
    };
    let year = asked.n("year") as i32;
    let tmdb = Some(asked.n("tmdb") as i64).filter(|&t| t > 0);
    let read_before = app.probes.get(&hash.to_ascii_lowercase());
    let media = read_before.and_then(|(media, _)| media);
    let unread = media.is_none();
    tb.seed_enrich(&id, title, year, tmdb, media);
    // Into the library now, so the title's page shows its poster and match straight away.
    app.sync_torbox_library();
    if unread {
        tb.ensure_enriched(
            &id,
            file.torrent_id,
            file.file_id,
            title,
            &file.file_name,
            year,
            tmdb,
        );
    }
    let lib = &app.library;
    let edition = lib
        .cloud_file(file.torrent_id, file.file_id)
        .ok()
        .flatten()
        .and_then(|c| lib.get_file(&c.file_id).ok().flatten())
        .and_then(|f| lib.get_edition(&f.edition_id).ok().flatten());
    let (title_id, edition_id) = edition.map(|e| (e.title_id, e.id)).unwrap_or_default();
    Ok(Ok(Taken {
        file,
        title_id,
        edition_id,
    }))
}

/// Deletes a torrent from the account, and here what only it had: its films in the
/// library, what is stored of them, and their scrub pictures.
pub fn give_up(app: &App, tb: &TorBox, torrent_id: u64) -> Result<(), String> {
    tb.delete_torrent(torrent_id)?;
    let gone = app.library.prune_torbox_torrent(torrent_id);
    for (file_id, identity) in gone.unwrap_or_default() {
        if let Some(v2) = app.v2_dir() {
            crate::pictures::making::remove(&v2, &file_id);
        }
        if let (Some(cache), Some(key)) = (app.cache.as_ref(), cache_key(&identity)) {
            cache.evict(&key);
        }
    }
    app.sync_torbox_library();
    Ok(())
}
