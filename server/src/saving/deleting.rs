//! Deleting films from this server's disk, when the manager says so. Whoever is watching one
//! is told that it is gone.

use crate::app::App;
use crate::library::folder::{ext, VIDEO_EXT};
use crate::library::{Library, LocalVideo, MediaFile, StorageKind, TitleKind};
use crate::refused::{broken, Refused, Why};
use shared::json::Value;
use std::path::{Path, PathBuf};

/// A whole film, show, season or episode.
pub fn delete(app: &App, id: &str) -> Result<(), Refused> {
    let done = delete_item(&app.root, &app.library, id);
    // Part of a show may be gone even if the rest couldn't go.
    stop_deleted(app);
    done?.iter().for_each(|id| app.markers.remove(id));
    app.refresh(true);
    Ok(())
}

/// One file's copy on this server, with its own subtitles, and nothing else: other copies
/// of the title stay. A file that isn't at TorBox either is the last one, so that needs
/// `even_the_last`.
pub fn delete_copy(app: &App, file_id: &str, even_the_last: bool) -> Result<(), Refused> {
    let Some(file) = app.library.get_file(file_id).map_err(broken)? else {
        return Why::Missing.say("file not found");
    };
    let places = app.library.locations(&file.id).map_err(broken)?;
    let at = |kind| places.iter().find(|l| l.kind == kind && l.available);
    let Some(here) = at(StorageKind::LocalPermanent) else {
        return Why::NotNow.say("This copy isn't on the server");
    };
    if at(StorageKind::TorBoxRemote).is_none() && !even_the_last {
        return Why::NotNow
            .say("This is the only copy of this file. Confirm to delete it for good.");
    }
    let path = match (&here.local_path, &here.rel_path) {
        (Some(p), _) if Path::new(p).is_absolute() => PathBuf::from(p),
        (_, Some(r)) => app.root.join(r),
        _ => return Why::NotNow.say("This copy's place on the server isn't known"),
    };
    delete_file(&app.root, &path, &subtitles(&file))?;
    stop_deleted(app);
    app.refresh(true);
    Ok(())
}

fn stop_deleted(app: &App) {
    let gone = |file: &str| !app.root.join(file).is_file();
    app.activity.stop(|s| !s.cloud && gone(&s.file_key));
}

/// Deletes what the id names from the library folder. Returns the ids of the videos that went.
fn delete_item(root: &Path, library: &Library, id: &str) -> Result<Vec<String>, Refused> {
    let found = library.by_app_id(id).map_err(broken)?;
    // Only what has a path has a place in the folder.
    let named = found.and_then(|f| Some((f.title.kind, f.alias.rel_path?)));
    let Some((kind, rel)) = named else {
        return Why::Missing.say("item not found");
    };
    let mut videos = library.local_videos().map_err(broken)?;
    // A season is named `<show's folder>#s<number>`.
    let season = |v: &LocalVideo| rel == format!("{}#s{}", v.folder(), v.season);
    videos.retain(|v| match kind {
        TitleKind::Show => v.folder() == rel,
        TitleKind::Season => season(v),
        TitleKind::Movie | TitleKind::Episode => v.rel == rel,
    });
    let Some(first) = videos.first() else {
        return Why::Missing.say("item not found");
    };
    let folder = root.join(first.folder());
    let whole_folder = match kind {
        TitleKind::Show => true,
        TitleKind::Movie => folder.is_dir() && !holds_another(&folder, &first.path),
        // Only its episodes: a show may have all its seasons in one folder.
        TitleKind::Season | TitleKind::Episode => false,
    };
    if whole_folder {
        delete_folder(root, &folder)?;
    } else {
        for v in &videos {
            let file = library.get_file(&v.file_id).map_err(broken)?;
            let subs = file.as_ref().map(subtitles).unwrap_or_default();
            delete_file(root, &v.path, &subs)?;
        }
    }
    Ok(videos.iter().map(LocalVideo::app_id).collect())
}

/// The subtitles beside a file.
fn subtitles(file: &MediaFile) -> Vec<PathBuf> {
    let subs = file.manifest.as_ref().and_then(|m| m.get("subs"));
    let subs = subs.map(Value::arr).unwrap_or_default().iter();
    let paths = subs.map(|s| s.s("file")).filter(|p| !p.is_empty());
    paths.map(PathBuf::from).collect()
}

/// Another film is in this film's folder. Its samples, trailers and other extras are not.
fn holds_another(folder: &Path, film: &Path) -> bool {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries.into_iter().any(|e| {
        let (path, name) = (e.path(), e.file_name());
        let name = name.to_string_lossy().to_lowercase();
        if path.is_dir() {
            return !is_extra(&name) && holds_another(&path, film);
        }
        let is_video = VIDEO_EXT.contains(&ext(&name).as_str());
        let stem = name.rsplit_once('.').map_or(&*name, |(stem, _)| stem);
        is_video && film != path && !is_extra(stem)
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
        return Why::Missing.say("target path missing");
    };
    if !path.starts_with(&root) || is_section(&root, &path) {
        return Why::Protected.say("refused to delete protected path");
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
fn delete_file(root: &Path, file: &Path, subs: &[PathBuf]) -> Result<(), Refused> {
    let file = inside(root, file)?;
    let subs: Vec<_> = subs
        .iter()
        .filter(|s| !belongs_to_another(s, &file))
        .collect();
    std::fs::remove_file(&file).map_err(broken)?;
    for sub in subs {
        if let Ok(sub) = inside(root, sub) {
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
fn belongs_to_another(sub: &Path, video: &Path) -> bool {
    let stem = |p: &Path| p.file_stem().map(|s| format!("{}.", s.to_string_lossy()));
    let (Some(own), Some(folder)) = (stem(video), video.parent()) else {
        return false;
    };
    let name = sub.file_name().unwrap_or_default().to_string_lossy();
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
    use crate::library::folder::Folder;
    use crate::library::OldFiles;
    use crate::saving::tests::Folder as Lib;

    fn delete(lib: &Lib, title: &str) {
        let library = Library::open_in_memory().unwrap();
        let folder = Folder::read(&lib.0);
        library.sync_folder(&folder, &OldFiles::default()).unwrap();
        let titles = library.local_titles().unwrap();
        let film = titles.iter().find(|t| t.title == title).unwrap();
        delete_item(&lib.0, &library, &film.app_id).unwrap();
    }

    #[test]
    fn only_the_film_goes_when_another_is_in_its_folder() {
        let lib = Lib::new("two-films");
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
