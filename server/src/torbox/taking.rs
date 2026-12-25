//! Taking a release into the TorBox account and the library, and giving one up.

use crate::app::App;
use crate::torbox::recognizing::Video;
use crate::torbox::{cache_key, TorBox};
use shared::json::Value;
use std::sync::Arc;

/// A film TorBox has ready, and the library title and edition it became ("" until the
/// library has caught up).
pub struct Taken {
    pub film: Video,
    pub title_id: String,
    pub edition_id: String,
}

/// Adds the release `asked` for (`hash`, `filename`, and the `tmdb`, `title` and `year` it
/// is of). Of a `kind` "show" all episodes in it come along. `Err` holds the torrent's id when TorBox still has to fetch it.
pub fn take(app: &App, tb: &Arc<TorBox>, asked: &Value) -> Result<Result<Taken, u64>, String> {
    let hash = asked.s("hash").trim().to_ascii_lowercase();
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid 40-character torrent info-hash".into());
    }
    app.choosing.looks.claim(&hash);
    let torrent = tb.account.add_release(&hash, false)?;
    let Some(t) = tb.account.torrent(torrent)?.filter(|t| t.ready) else {
        return Ok(Err(torrent));
    };
    let file = t.film(asked.s("filename"));
    let file = file.ok_or("There is no film in this release")?;
    // Asked for now, so it starts sooner when it is played.
    let _ = tb.account.link(t.id, file.id);

    let title = match asked.s("title") {
        "" => &file.short_name,
        title => title,
    };
    let film = Video {
        torrent: t.id,
        file: file.id,
        file_name: file.short_name.clone(),
        title: title.into(),
        year: asked.n("year") as i32,
        episode: asked.s("kind") == "show",
    };
    let tmdb_id = Some(asked.n("tmdb") as i64).filter(|&id| id > 0);
    // Without a name the file is only a guess, maybe not the one that was looked into.
    let named = !film.episode || !asked.s("filename").is_empty();
    let look = app.choosing.looks.at(&hash).filter(|_| named);
    let media = look.and_then(|look| look.media);
    let unread = media.is_none();
    tb.introduce(&film, tmdb_id, media);
    if film.episode {
        let others = Video::all_in(&t).into_iter();
        for other in others.filter(|v| v.file != film.file) {
            let of_the_show = Video {
                title: film.title.clone(),
                year: film.year,
                episode: true,
                ..other
            };
            tb.introduce(&of_the_show, tmdb_id, None);
        }
    }
    // Into the library now, so the title's page shows its poster and match straight away.
    app.sync_torbox_library();
    if unread {
        tb.recognize(film.clone(), tmdb_id);
    }
    let lib = &app.library;
    let edition = lib
        .cloud_file(film.torrent, film.file)
        .ok()
        .flatten()
        .and_then(|c| lib.get_file(&c.file_id).ok().flatten())
        .and_then(|f| lib.get_edition(&f.edition_id).ok().flatten());
    let (title_id, edition_id) = edition.map(|e| (e.title_id, e.id)).unwrap_or_default();
    Ok(Ok(Taken {
        film,
        title_id,
        edition_id,
    }))
}

/// Deletes a torrent from the account, and here what only it had: its films in the
/// library, what is stored of them, and their scrub pictures. Whoever is watching one is told
/// that it is gone.
pub fn give_up(app: &App, tb: &TorBox, torrent: u64) -> Result<(), String> {
    let films = app.library.torbox_files(torrent).unwrap_or_default();
    tb.account.delete(torrent)?;
    let unnamed = format!("torbox/{torrent}/");
    app.activity.stop(|s| {
        let key = &s.file_key;
        s.cloud && (key.starts_with(&unnamed) || films.iter().any(|(id, _)| id == key))
    });
    let gone = app.library.prune_torbox_torrent(torrent);
    for (file_id, _) in gone.unwrap_or_default() {
        if let Some(v2) = app.v2_dir() {
            crate::pictures::making::remove(&v2, &file_id);
        }
    }
    if let Some(cache) = &app.cache {
        for key in films.iter().filter_map(|(_, identity)| cache_key(identity)) {
            // What can't be deleted now goes with `App::clear_deleted_films`.
            let _ = cache.delete(&key);
        }
    }
    app.sync_torbox_library();
    Ok(())
}
