//! Which scrub pictures an app gets for a film: the finished strip, else what there is of
//! one still being made, else one made by an older version of the server.

use crate::app::{App, ThumbPayload};
use crate::json::Value;
use crate::pictures::strip;
use std::path::PathBuf;

pub enum Showing {
    /// A finished strip, as it is on disk.
    File(PathBuf),
    /// A finished strip, in the form older apps read.
    Rewritten(Vec<u8>),
    /// The pictures so far.
    Partial(Vec<u8>),
    /// The app has as many as there are.
    NothingNew,
}

/// `have` is how many pictures of an unfinished strip the app already holds. Apps from
/// before `MCT2` (`new_app` false) are given `MCT1`.
pub fn showing(app: &App, id: &str, new_app: bool, have: Option<&str>) -> Option<Showing> {
    let file = match app.thumb_strip_v2_or_partial(id) {
        Some(ThumbPayload::Complete(file)) => file,
        Some(ThumbPayload::Partial(_, n)) if have == Some(&*n.to_string()) => {
            return Some(Showing::NothingNew)
        }
        Some(ThumbPayload::Partial(bin, _)) if new_app => return Some(Showing::Partial(bin)),
        Some(ThumbPayload::Partial(bin, _)) => return strip::as_mct1(&bin).map(Showing::Partial),
        None => app.legacy_strip(id)?,
    };
    if new_app || strip::is_mct1(&file) {
        return Some(Showing::File(file));
    }
    strip::as_mct1(&std::fs::read(&file).ok()?).map(Showing::Rewritten)
}

/// Says in an item's JSON, and in those of the episodes in it, how many pictures there are
/// when the library doesn't know of a finished strip.
pub fn count_in(app: &App, item: &mut Value) {
    if matches!(item.s("type"), "movie" | "episode") && item.get("thumbs").is_none() {
        let partial = app.partial_thumb_count_v1(item.s("id"));
        if partial > 0 {
            item.push("thumbs", partial as i64);
            item.push("thumbs_partial", true);
        } else if item.s("source") == "local" {
            let count = app.legacy_thumb_count(item.s("id"));
            if count > 0 {
                item.push("thumbs", count);
            }
        }
    }
    let Value::Obj(fields) = item else { return };
    for (key, inside) in fields {
        if let ("seasons" | "episodes", Value::Arr(items)) = (key.as_str(), inside) {
            items.iter_mut().for_each(|i| count_in(app, i));
        }
    }
}
