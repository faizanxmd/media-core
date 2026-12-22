//! Deleting films from the server when the manager says so, and trying a download again.

use crate::app::App;
use crate::library::StorageKind;
use crate::saving::filing::{delete_item, remove_local_file, Job, NewJob};
use std::path::{Path, PathBuf};

type Refused = (u16, String);

fn no<T>(status: u16, why: &str) -> Result<T, Refused> {
    Err((status, why.into()))
}

/// A whole film, show, season or episode, from the folder it is in.
pub fn delete(app: &App, id: &str) -> Result<(), Refused> {
    delete_item(&app.root, &app.catalog(), id)?;
    app.markers.remove(id);
    app.refresh(true);
    Ok(())
}

/// One file's copy on this server, with its own subtitles, and nothing else: other copies
/// of the title stay. A file that isn't at TorBox either is the last one, so that needs
/// `even_the_last`.
pub fn delete_copy(app: &App, file_id: &str, even_the_last: bool) -> Result<(), Refused> {
    let broken = |e: crate::library::Error| (500, e.to_string());
    let Some(file) = app.library.get_file(file_id).map_err(broken)? else {
        return no(404, "file not found");
    };
    let places = app.library.locations(&file.id).map_err(broken)?;
    let at = |kind| places.iter().find(|l| l.kind == kind && l.available);
    let Some(here) = at(StorageKind::LocalPermanent) else {
        return no(409, "This copy isn't on the server");
    };
    if at(StorageKind::TorBoxRemote).is_none() && !even_the_last {
        return no(
            409,
            "This is the only copy of this file. Confirm to delete it for good.",
        );
    }
    let path = match (&here.local_path, &here.rel_path) {
        (Some(p), _) if Path::new(p).is_absolute() => PathBuf::from(p),
        (_, Some(r)) => app.root.join(r),
        _ => return no(409, "This copy's place on the server isn't known"),
    };
    let real = path.canonicalize().ok();
    let is_it = |f: &PathBuf| f.canonicalize().ok() == real;
    let catalog = app.catalog();
    let known = catalog
        .items()
        .iter()
        .find(|it| it.file.as_ref().is_some_and(is_it));
    let subs = known.map(|it| it.subs.clone()).unwrap_or_default();
    remove_local_file(&app.root, &path, &subs)?;
    app.refresh(true);
    Ok(())
}

/// Tries a failed or cancelled download again. A TorBox download asks for a fresh link,
/// since the old one has usually expired.
pub fn retry(app: &App, id: &str) -> Result<Job, Refused> {
    let Some(job) = app.filing.list().into_iter().find(|j| j.id == id) else {
        return no(404, "job not found");
    };
    if !matches!(job.state.as_str(), "failed" | "cancelled") {
        return no(
            409,
            "Only a failed or cancelled download can be tried again",
        );
    }
    let mut url = job.url.clone();
    if let Some((torrent, file)) = crate::saving::place(&job) {
        let Some(tb) = app.torbox.as_ref() else {
            return no(503, "TorBox is not set up");
        };
        let Ok(fresh) = tb.request_dl(torrent, file) else {
            return no(502, "TorBox didn't give a fresh link. Try again later.");
        };
        url = fresh;
    }
    let kind = if job.kind == "auto" {
        ""
    } else {
        job.kind.as_str()
    };
    app.filing.add_job(NewJob {
        url,
        kind: kind.into(),
        title: job.title,
        year: job.year,
        season: job.season,
        episode: job.episode,
        source: job.source,
    })
}
