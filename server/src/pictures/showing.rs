//! Which scrub pictures an app gets for a film: the finished strip, else what there is of
//! one still being made.

use crate::app::App;
use crate::library::MediaFile;
use crate::pictures::strip::strip_path;
use crate::pictures::unfinished::{as_strip, part_path, progress};
use shared::json::Value;
use std::path::PathBuf;

pub enum Showing {
    /// A finished strip, as it is on disk.
    File(PathBuf),
    /// The pictures so far.
    Partial(Vec<u8>),
    /// The app has as many as there are.
    NothingNew,
}

/// `have` is how many pictures of an unfinished strip the app already holds.
pub fn showing(app: &App, id: &str, have: Option<&str>) -> Option<Showing> {
    let (dir, film) = film(app, id)?;
    let strip = strip_path(&dir, &film.id);
    if strip.is_file() {
        return Some(Showing::File(strip));
    }
    if film.thumb_count > 0 {
        // The strip is gone: the worker makes it again.
        let _ = app.library.set_thumb_count(&film.id, 0);
    }
    let (strip, pictures) = as_strip(&dir, &film.id)?;
    let nothing_new = have == Some(&*pictures.to_string());
    Some(if nothing_new {
        Showing::NothingNew
    } else {
        Showing::Partial(strip)
    })
}

/// Says in an item's JSON, and in those of the episodes in it, how many pictures there are
/// when the library doesn't know of a finished strip.
pub fn count_in(app: &App, item: &mut Value) {
    if matches!(item.s("type"), "movie" | "episode") && item.get("thumbs").is_none() {
        let film = film(app, item.s("id"));
        let so_far = film.and_then(|(dir, film)| progress(&part_path(&dir, &film.id)));
        if let Some(p) = so_far.filter(|p| p.pictures > 0) {
            item.push("thumbs", p.pictures as i64);
            item.push("thumbs_partial", true);
        }
    }
    let Value::Obj(fields) = item else { return };
    for (key, inside) in fields {
        if let ("seasons" | "episodes", Value::Arr(items)) = (key.as_str(), inside) {
            items.iter_mut().for_each(|i| count_in(app, i));
        }
    }
}

/// The folder strips are in, and the film an app's id names.
fn film(app: &App, id: &str) -> Option<(PathBuf, MediaFile)> {
    let known = app.library.by_app_id(id).ok()??;
    Some((app.v2_dir()?, known.file?))
}
