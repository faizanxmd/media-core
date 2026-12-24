//! Which scrub pictures an app gets for a film: the finished strip, else what there is of
//! one still being made.

use crate::app::App;
use crate::library::MediaFile;
use crate::pictures::strip::strip_path;
use crate::pictures::unfinished::as_strip;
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

/// The folder strips are in, and the film an app's id names.
fn film(app: &App, id: &str) -> Option<(PathBuf, MediaFile)> {
    let known = app.library.by_app_id(id).ok()??;
    Some((app.v2_dir()?, known.file?))
}
