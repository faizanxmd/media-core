//! Deleting films from this server's disk, when the manager says so. Whoever is watching one
//! is told that it is gone.

use crate::app::App;
use crate::library::folder::{ext, Catalog, Item, Kind, Sub, VIDEO_EXT};
use crate::library::StorageKind;
use crate::saving::{broken, no, Refused};
use std::path::{Path, PathBuf};

/// A whole film, show, season or episode.
pub fn delete(app: &App, id: &str) -> Result<(), Refused> {
    let done = delete_item(&app.root, &app.catalog(), id);
    // Part of a show may be gone even if the rest couldn't go.
    stop_deleted(app);
    done?;
    app.markers.remove(id);
    app.refresh(true);
    Ok(())
}

/// One file's copy on this server, with its own subtitles, and nothing else: other copies
/// of the title stay. A file that isn't at TorBox either is the last one, so that needs
/// `even_the_last`.
pub fn delete_copy(app: &App, file_id: &str, even_the_last: bool) -> Result<(), Refused> {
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
    let mut items = catalog.items().iter();
    let known = items.find(|it| it.file.as_ref().is_some_and(is_it));
    delete_file(&app.root, &path, known.map_or(&[], |it| &it.subs))?;
    stop_deleted(app);
    app.refresh(true);
    Ok(())
}

fn stop_deleted(app: &App) {
    let gone = |file: &str| !app.root.join(file).is_file();
    app.activity.stop(|s| !s.cloud && gone(&s.file_key));
}

fn delete_item(root: &Path, catalog: &Catalog, id: &str) -> Result<(), Refused> {
    let Some(it) = catalog.get(id) else {
        return no(404, "item not found");
    };
    let file = |it: &Item| match &it.file {
        Some(f) => delete_file(root, f, &it.subs),
        None => no(404, "file not found"),
    };
    let folder = root.join(it.folder());
    match it.kind {
        Kind::Episode => file(it),
        // Only its episodes: a show may have all its seasons in one folder.
        Kind::Season => it.eps.iter().try_for_each(|&e| file(catalog.item(e))),
        Kind::Show => delete_folder(root, &folder),
        Kind::Movie if folder.is_dir() && !holds_another(&folder, it) => {
            delete_folder(root, &folder)
        }
        Kind::Movie => file(it),
    }
}

/// Another film is in this film's folder. Its samples, trailers and other extras are not.
fn holds_another(folder: &Path, film: &Item) -> bool {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries.into_iter().any(|e| {
        let (path, name) = (e.path(), e.file_name());
        let name = name.to_string_lossy().to_lowercase();
        if path.is_dir() {
            return !is_extra(&name) && holds_another(&path, film);
        }
        let is_video = VIDEO_EXT.contains(&ext(&name).as_str());
        let stem = name.rsplit_once('.').map_or(&*name, |(stem, _)| stem);
        is_video && film.file.as_ref() != Some(&path) && !is_extra(stem)
    })
}

/// A folder of extras, or a file whose name ends as extras' names do ("Heat-trailer"). A
/// film may well be called "The Interview", so a word elsewhere in the name says nothing.
fn is_extra(name: &str) -> bool {
    let words = [
        "sample",
        "trailer",
        "featurette",
        "extra",
        "bonus",
        "deleted scene",
        "behind the scenes",
    ];
    let name = name.trim_end_matches('s');
    words
        .iter()
        .any(|w| name.ends_with(w.trim_end_matches('s')))
}

/// The real path of something in the library, never the library itself or its two sections.
fn inside(root: &Path, path: &Path) -> Result<PathBuf, Refused> {
    let root = root.canonicalize().map_err(broken)?;
    let Ok(path) = path.canonicalize() else {
        return no(404, "target path missing");
    };
    if !path.starts_with(&root) || is_section(&root, &path) {
        return no(403, "refused to delete protected path");
    }
    Ok(path)
}

fn is_section(root: &Path, path: &Path) -> bool {
    path == root || path == root.join("Movies") || path == root.join("TV Shows")
}

fn delete_folder(root: &Path, folder: &Path) -> Result<(), Refused> {
    std::fs::remove_dir_all(inside(root, folder)?).map_err(broken)
}

/// Deletes one video in the library, its subtitles, and folders left empty.
fn delete_file(root: &Path, file: &Path, subs: &[Sub]) -> Result<(), Refused> {
    let file = inside(root, file)?;
    let subs: Vec<_> = subs
        .iter()
        .filter(|s| !belongs_to_another(s, &file))
        .collect();
    std::fs::remove_file(&file).map_err(broken)?;
    for sub in subs {
        if let Ok(sub) = inside(root, &sub.file) {
            let _ = std::fs::remove_file(sub);
        }
    }
    let root = root.canonicalize().map_err(broken)?;
    for folder in file.ancestors().skip(1) {
        // Only an empty one goes.
        if is_section(&root, folder) || std::fs::remove_dir(folder).is_err() {
            break;
        }
    }
    Ok(())
}

/// "Dune.Part.Two.en.srt" also starts like "Dune.mkv", but is "Dune.Part.Two.mkv"'s.
fn belongs_to_another(sub: &Sub, video: &Path) -> bool {
    let stem = |p: &Path| p.file_stem().map(|s| format!("{}.", s.to_string_lossy()));
    let (Some(own), Some(folder)) = (stem(video), video.parent()) else {
        return false;
    };
    let name = sub.file.file_name().unwrap_or_default().to_string_lossy();
    let beside = std::fs::read_dir(folder).into_iter().flatten().flatten();
    beside.map(|e| e.path()).any(|p| {
        let is_video = VIDEO_EXT.contains(&ext(&p.to_string_lossy()).as_str());
        let other = stem(&p).filter(|s| is_video && s.len() > own.len());
        other.is_some_and(|s| name.starts_with(&s))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saving::tests::Folder;

    fn delete(lib: &Folder, title: &str) {
        let catalog = Catalog::scan(&lib.0, None);
        let film = catalog.items().iter().find(|it| it.title == title);
        delete_item(&lib.0, &catalog, &film.unwrap().id).unwrap();
    }

    #[test]
    fn only_the_film_goes_when_another_is_in_its_folder() {
        let lib = Folder::new("two-films");
        lib.put("Movies/Dune/Dune.mkv", 300);
        lib.put("Movies/Dune/Dune.en.srt", 5);
        lib.put("Movies/Dune/Dune.Part.Two.mkv", 200);
        lib.put("Movies/Dune/Dune.Part.Two.en.srt", 5);
        lib.put("Movies/Heat/Heat.mkv", 300);
        lib.put("Movies/Heat/Heat-trailer.mkv", 20);
        lib.put("Movies/Heat/Extras/Making of.mkv", 100);
        delete(&lib, "Dune");
        delete(&lib, "Heat");
        let left = ["Dune.Part.Two.en.srt", "Dune.Part.Two.mkv"];
        assert_eq!(lib.files("Movies/Dune"), left);
        assert!(!lib.0.join("Movies/Heat").exists());
    }
}
