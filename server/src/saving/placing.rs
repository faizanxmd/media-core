//! Where a film or an episode belongs in the library, and moving it there:
//! `Movies/Title (Year)/Title (Year).mkv` or `TV Shows/Show/Season 01/Show - S01E02.mkv`.

use crate::library::catalog::{ext, VIDEO_EXT};
use crate::library::names::{clean, ep_parts, guess_release, norm_title, split_title_year};
use crate::saving::jobs::Job;
use std::path::{Path, PathBuf};

/// Fills in what the job doesn't say about its film from the file's name.
pub fn read_name(job: &mut Job, name: &str) {
    let guess = guess_release(name);
    if job.kind.is_empty() {
        job.kind = if guess.show { "show" } else { "movie" }.into();
    }
    if job.title.is_empty() {
        job.title = safe_name(&guess.title);
        if job.year == 0 {
            job.year = guess.year;
        }
    }
}

/// The place in the library (a path inside it) for a job's film, which TorBox calls `name`.
pub fn place_for(root: &Path, job: &Job, name: &str) -> Result<String, String> {
    let ext = ext(name);
    if !VIDEO_EXT.contains(&ext.as_str()) {
        return Err(format!("{name} isn't a video"));
    }
    let title = safe_name(&job.title);
    if title.is_empty() {
        return Err(format!("no title to be read from {name}"));
    }
    let place = if job.kind == "show" {
        // Into the show's folder when it's already here.
        let show = existing_show(root, &title, job.year).unwrap_or(title);
        let (season, episode) = number(job, name);
        let own = if episode > 0 {
            format!("{show} - S{season:02}E{episode:02}")
        } else {
            // No number to read: it keeps its own name, after the numbered ones.
            let stem = Path::new(name).file_stem().and_then(|s| s.to_str());
            safe_name(&clean(stem.unwrap_or("")))
        };
        if own.is_empty() {
            return Err(format!("cannot name {name}"));
        }
        format!("TV Shows/{show}/Season {season:02}/{own}.{ext}")
    } else {
        let film = match job.year {
            year if year > 0 => format!("{title} ({year})"),
            _ => title,
        };
        format!("Movies/{film}/{film}.{ext}")
    };
    if root.join(&place).exists() {
        return Err(format!("{place} is already in the library"));
    }
    Ok(place)
}

/// Season and episode: from the file's name when it marks them, else what the job says.
fn number(job: &Job, name: &str) -> (i32, i32) {
    let (season, episode, named) = ep_parts(name);
    if episode > 0 && (named || season > 0) {
        (season, episode)
    } else if job.season > 0 && job.episode > 0 {
        (job.season, job.episode)
    } else if job.season > 0 {
        (job.season, episode)
    } else {
        (1, 0)
    }
}

/// Moves a job's film from its folder to its place. When the server stopped halfway, this
/// carries on. `false`: the film is in neither.
pub fn move_in(root: &Path, folder: &Path, job: &Job) -> Result<bool, String> {
    let to = root.join(&job.placed);
    let whole = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == job.total);
    if whole(&to) {
        return Ok(true);
    }
    if to.exists() {
        return Err(format!("{} is already in the library", job.placed));
    }
    let mut files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let Some(from) = files.find_map(|f| Some(f.path()).filter(|p| whole(p))) else {
        return Ok(false);
    };
    move_file(&from, &to).map_err(|e| format!("moving {}: {e}", job.placed))?;
    Ok(true)
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(folder) = to.parent() {
        std::fs::create_dir_all(folder)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Another disk: it has its own name only once all of it is there.
    let part = PathBuf::from(format!("{}.mc.tmp", to.display()));
    let copied = std::fs::copy(from, &part)
        .and_then(|_| std::fs::File::open(&part)?.sync_all())
        .and_then(|()| std::fs::rename(&part, to));
    if copied.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    copied
}

/// A show folder already in the library with this title (and year, when both have one).
fn existing_show(root: &Path, title: &str, year: i32) -> Option<String> {
    let want = norm_title(title);
    let mut found = None;
    for e in std::fs::read_dir(root.join("TV Shows")).ok()?.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let (t, y) = split_title_year(&name);
        let other_year = year > 0 && y > 0 && y != year;
        if !e.path().is_dir() || norm_title(&t) != want || other_year {
            continue;
        }
        found = Some(name);
        if year == 0 || y == year {
            break;
        }
    }
    found
}

/// A name with nothing in it that a file or folder can't have.
pub fn safe_name(s: &str) -> String {
    let bad = |c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c);
    let spaced = s.replace(bad, " ");
    let words: Vec<_> = spaced.split_whitespace().collect();
    words.join(" ").trim_matches('.').trim().to_string()
}
