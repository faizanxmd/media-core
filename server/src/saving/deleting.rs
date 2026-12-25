//! Deleting what the owner is done with, everywhere at once: from the library folder, the
//! TorBox account, what is stored of it, and the list of titles. How far people are in it is
//! kept. Whoever is watching it is told that it is gone.

use crate::app::App;
use crate::library::folder::{ext, VIDEO_EXT};
use crate::library::{Bundle, Held, Library, LocalVideo, MediaFile, TitleKind};
use crate::refused::{broken, Refused, Why};
use crate::torbox::taking;
use shared::json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What goes when a title, or one copy of it, is deleted.
pub struct Going {
    /// The title, when all of it goes.
    title: Option<String>,
    kind: TitleKind,
    files: Vec<Held>,
    /// The torrents they are in.
    bundles: BTreeSet<Bundle>,
    /// Files of other titles in those torrents. TorBox can't keep them.
    others: Vec<Held>,
    /// The names of what is lost of others.
    pub also: BTreeSet<String>,
}

impl Going {
    /// `id` names a title as the apps or the manager know it, `file_id` one copy.
    pub fn find(app: &App, id: &str, file_id: &str) -> Result<Going, Refused> {
        let library = &app.library;
        let title = if file_id.is_empty() {
            let known = library.by_app_id(id).map_err(broken)?.map(|f| f.title);
            let known = known.map_or_else(|| library.get_title(id), |t| Ok(Some(t)));
            known.map_err(broken)?
        } else {
            let file = library.get_file(file_id).map_err(broken)?;
            let edition = file.map(|f| library.get_edition(&f.edition_id));
            let edition = edition.transpose().map_err(broken)?.flatten();
            let title = edition.map(|e| library.get_title(&e.title_id));
            title.transpose().map_err(broken)?.flatten()
        };
        let Some(title) = title else {
            return Why::Missing.say("item not found");
        };
        let mut files = library.held_by(&title.id).map_err(broken)?;
        files.retain(|f| file_id.is_empty() || f.file_id == file_id);
        let bundles: BTreeSet<_> = files.iter().filter_map(|f| f.bundle.clone()).collect();
        let mut others = vec![];
        for bundle in &bundles {
            let all = library.held_in(&bundle.hash).map_err(broken)?;
            let others_in = |h: &Held| files.iter().all(|f| f.file_id != h.file_id);
            others.extend(all.into_iter().filter(others_in));
        }
        let lost = others.iter().filter(|f| !f.here);
        Ok(Going {
            also: lost.map(|f| f.name.clone()).collect(),
            title: file_id.is_empty().then_some(title.id),
            kind: title.kind,
            files,
            bundles,
            others,
        })
    }

    pub fn delete(&self, app: &App, with_others: bool) -> Result<(), Refused> {
        if !self.also.is_empty() && !with_others {
            let also: Vec<_> = self.also.iter().map(String::as_str).collect();
            let also = also.join(", ");
            return Why::NotNow.say(format!(
                "It came as one download with {also}, so deleting it deletes that too"
            ));
        }
        self.stop_saving(app)?;
        if self.files.iter().any(|f| f.here) {
            let gone = delete_files(&app.root, &app.library, &self.files, self.kind);
            // Some may be gone even if the rest couldn't go.
            app.activity
                .stop(|s| !s.cloud && !app.root.join(&s.file_key).is_file());
            app.refresh(true);
            gone?.iter().for_each(|id| app.markers.remove(id));
        }
        if let Some(tb) = &app.torbox {
            let hashes = self.bundles.iter().map(|b| b.hash.clone());
            tb.leaving.add(hashes).map_err(broken)?;
        }
        for bundle in &self.bundles {
            taking::give_up(app, bundle.torrent);
        }
        let all = || self.files.iter().chain(&self.others);
        let files: Vec<_> = all().map(|f| f.file_id.clone()).collect();
        let titles = all().flat_map(|f| f.titles.clone());
        let titles: BTreeSet<_> = titles.chain(self.title.clone()).collect();
        let titles: Vec<_> = titles.into_iter().collect();
        app.library.let_go(&files, &titles).map_err(broken)?;
        app.clear_torbox();
        Ok(())
    }

    /// Nothing of it is saved into the library folder any more.
    fn stop_saving(&self, app: &App) -> Result<(), Refused> {
        let ours = |torrent| self.bundles.iter().any(|b| b.torrent == torrent);
        for job in app.jobs.list() {
            if !job.state.is_over() && job.film.is_some_and(|(torrent, _)| ours(torrent)) {
                app.jobs.act(&job.id, "cancel")?;
            }
        }
        Ok(())
    }
}

/// Deletes files from the library folder. Returns the ids of the videos that went.
fn delete_files(
    root: &Path,
    library: &Library,
    files: &[Held],
    kind: TitleKind,
) -> Result<Vec<String>, Refused> {
    let ours = |v: &LocalVideo| files.iter().any(|f| f.file_id == v.file_id);
    let all = library.local_videos().map_err(broken)?;
    let (videos, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(ours);
    let paths: Vec<&Path> = videos.iter().map(|v| v.path.as_path()).collect();
    for v in &videos {
        let folder = root.join(v.folder());
        let shared = || rest.iter().any(|r| r.folder() == v.folder());
        let whole_folder = match kind {
            TitleKind::Show => folder.is_dir() && !shared(),
            TitleKind::Movie => folder.is_dir() && !shared() && !holds_another(&folder, &paths),
            // Only its episodes: a show may have all its seasons in one folder.
            TitleKind::Season | TitleKind::Episode => false,
        };
        if whole_folder {
            delete_folder(root, &folder)?;
        } else if v.path.exists() {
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

/// Another film than these is in this folder. Its samples, trailers and other extras are not.
fn holds_another(folder: &Path, films: &[&Path]) -> bool {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries.into_iter().any(|e| {
        let (path, name) = (e.path(), e.file_name());
        let name = name.to_string_lossy().to_lowercase();
        if path.is_dir() {
            return !is_extra(&name) && holds_another(&path, films);
        }
        let is_video = VIDEO_EXT.contains(&ext(&name).as_str());
        let stem = name.rsplit_once('.').map_or(&*name, |(stem, _)| stem);
        is_video && !films.contains(&path.as_path()) && !is_extra(stem)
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
        let film = library.by_app_id(&film.app_id).unwrap().unwrap().title;
        let files = library.held_by(&film.id).unwrap();
        delete_files(&lib.0, &library, &files, film.kind).unwrap();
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
