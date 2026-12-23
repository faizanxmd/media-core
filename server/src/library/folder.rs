//! What is in the library folder: films, shows, seasons and episodes, read from
//! `Movies/<Title> (<Year>)/…` and `TV Shows/<Show>/Season NN/<Show> - S01E01.ext`.
//!
//! This only reads names, sizes, times and the subtitles beside each video, for `gather` to
//! bring into the database. Everybody else asks the database (`local`).
//!
//! An item's id comes from its path (the first 6 bytes of the SHA-1 of the path inside the
//! library). Watch progress and the apps' bookmarks hang on those ids, so the rules for names
//! and ids must stay as they are. Folders and files whose names start with a dot are skipped,
//! as are links.

use crate::hash::{hex, sha1};
use crate::library::names::{clean, ep_parts, lang_name, season_dir, sort_key, split_title_year};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const VIDEO_EXT: &[&str] = &["mkv", "mp4", "m4v", "avi", "mov", "ts", "m2ts", "webm"];

/// A subtitle file beside a video (`Film.en.forced.srt`).
#[derive(Clone, Debug, PartialEq)]
pub struct Sub {
    pub lang: String,
    pub label: String,
    pub mime: &'static str,
    pub forced: bool,
    pub file: PathBuf,
}

/// A film, or an episode of a show.
#[derive(Clone, Debug)]
pub struct Video {
    pub id: String,
    pub title: String,
    /// A film's (0 when its name doesn't say, and for episodes).
    pub year: i32,
    pub season: i32,
    pub episode: i32,
    /// The file's time, in Unix seconds.
    pub added: i64,
    pub size: i64,
    pub file: PathBuf,
    /// Its path inside the library, `/`-separated.
    pub rel: String,
    pub subs: Vec<Sub>,
}

#[derive(Clone, Debug)]
pub struct Season {
    pub id: String,
    /// 0 for specials.
    pub number: i32,
    pub episodes: Vec<Video>,
}

#[derive(Clone, Debug)]
pub struct Show {
    pub id: String,
    pub title: String,
    pub year: i32,
    /// Inside the library.
    pub folder: String,
    /// In viewing order: specials last.
    pub seasons: Vec<Season>,
}

/// The library folder, as it is on the disk now. Films and shows are sorted by title.
#[derive(Clone, Debug, Default)]
pub struct Folder {
    pub films: Vec<Video>,
    pub shows: Vec<Show>,
}

/// An item's id: the first 6 bytes of the SHA-1 of its path in the library, in hex.
/// Seasons are `<show folder>#s<n>`.
pub fn path_id(rel: &str) -> String {
    hex(&sha1(rel.as_bytes())[..6])
}

/// The lower-case extension, without the dot.
pub fn ext(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    base.rfind('.')
        .map(|i| base[i + 1..].to_ascii_lowercase())
        .unwrap_or_default()
}

fn stem(name: &str) -> &str {
    name.rfind('.').map_or(name, |i| &name[..i])
}

fn is_video(name: &str) -> bool {
    VIDEO_EXT.contains(&ext(name).as_str())
}

/// "Sample" clips don't take a film's or an episode's place.
fn is_sample(n: &Node) -> bool {
    n.name.to_lowercase().contains("sample") && n.size < 400_000_000
}

/// When a file was last written, in Unix seconds.
pub(super) fn file_time(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// A folder or file in the library.
struct Node {
    name: String,
    /// Inside the library, `/`-separated.
    path: String,
    dir: bool,
    size: i64,
    added: i64,
    children: Vec<Node>,
}

/// Reads a folder through, leaving out dot-names, links and names that aren't UTF-8.
fn scan_tree(abs: &Path, rel: &str) -> Node {
    let mut n = Node {
        name: rel.rsplit('/').next().unwrap_or("").to_string(),
        path: rel.to_string(),
        dir: true,
        size: 0,
        added: 0,
        children: Vec::new(),
    };
    for e in std::fs::read_dir(abs).into_iter().flatten().flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        let path = format!("{rel}/{name}");
        let c = if ft.is_dir() {
            scan_tree(&e.path(), &path)
        } else if ft.is_file() {
            let Ok(m) = e.metadata() else { continue };
            Node {
                name,
                path,
                dir: false,
                size: m.len() as i64,
                added: file_time(&m),
                children: Vec::new(),
            }
        } else {
            continue;
        };
        n.size += c.size;
        n.added = n.added.max(c.added);
        n.children.push(c);
    }
    n.children.sort_by_cached_key(|c| c.name.to_lowercase());
    n
}

/// The film's or show's own folder (or loose file) a path in the library is under:
/// `TV Shows/Dark/Season 01/…` is `TV Shows/Dark`'s. TMDB's matches are kept by it.
pub fn title_folder(rel: &str) -> &str {
    let second = rel.match_indices('/').nth(1);
    second.map_or(rel, |(at, _)| &rel[..at])
}

/// Changes when something was added to the library's folders or taken out: time to read them
/// again.
pub fn signature(root: &Path) -> u64 {
    let stamp = |p: &Path| -> u64 {
        std::fs::metadata(p)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64)
    };
    let mut sig = 0u64;
    let mut add = |p: &Path| sig = sig.wrapping_mul(31).wrapping_add(stamp(p));
    for sec in ["Movies", "TV Shows"] {
        let top = root.join(sec);
        add(&top);
        for e in std::fs::read_dir(&top).into_iter().flatten().flatten() {
            let hidden = e.file_name().to_string_lossy().starts_with('.');
            if hidden || !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            add(&e.path());
            for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let hidden = f.file_name().to_string_lossy().starts_with('.');
                if !hidden && f.file_type().is_ok_and(|t| t.is_dir()) {
                    add(&f.path());
                }
            }
        }
    }
    sig
}

impl Folder {
    pub fn read(root: &Path) -> Folder {
        let movies = scan_tree(&root.join("Movies"), "Movies");
        let shows = scan_tree(&root.join("TV Shows"), "TV Shows");
        let mut beside = Beside::default();
        let films = movies.children.iter();
        let mut films: Vec<Video> = films.filter_map(|n| film(root, n, &mut beside)).collect();
        let folders = shows.children.iter().filter(|d| d.dir);
        let mut shows: Vec<Show> = folders.filter_map(|d| show(root, d, &mut beside)).collect();
        films.sort_by_cached_key(|f| sort_key(&f.title));
        shows.sort_by_cached_key(|s| sort_key(&s.title));
        Folder { films, shows }
    }

    pub fn videos(&self) -> impl Iterator<Item = &Video> {
        let seasons = self.shows.iter().flat_map(|s| &s.seasons);
        self.films.iter().chain(seasons.flat_map(|s| &s.episodes))
    }
}

/// A film: a folder's biggest video, or a video on its own.
fn film(root: &Path, n: &Node, beside: &mut Beside) -> Option<Video> {
    let mut video: Option<&Node> = None;
    if n.dir {
        biggest_video(n, &mut video);
    } else if is_video(&n.name) {
        video = Some(n);
    }
    let name = if n.dir { &n.name[..] } else { stem(&n.name) };
    let (title, year) = split_title_year(name);
    Some(Video {
        year,
        ..beside.video(root, video?, title)
    })
}

fn biggest_video<'a>(n: &'a Node, video: &mut Option<&'a Node>) {
    for ch in &n.children {
        if ch.dir {
            biggest_video(ch, video);
        } else if is_video(&ch.name) && !is_sample(ch) && video.is_none_or(|v| ch.size > v.size) {
            *video = Some(ch);
        }
    }
}

/// The videos under a show's folder, by season.
#[derive(Default)]
struct Episodes<'a> {
    /// As (episode, title, file).
    numbered: HashMap<i32, Vec<(i32, String, &'a Node)>>,
    unnumbered: HashMap<i32, Vec<&'a Node>>,
}

impl<'a> Episodes<'a> {
    /// `season`: what the folders above say, 0 when they don't.
    fn find(&mut self, n: &'a Node, season: i32) {
        for ch in &n.children {
            if ch.dir {
                let season = match season_dir(&ch.name) {
                    Some(s) => s,
                    None if ch.name.eq_ignore_ascii_case("Specials") => 0,
                    None => season,
                };
                self.find(ch, season);
            } else if is_video(&ch.name) && !is_sample(ch) {
                self.add(ch, season);
            }
        }
    }

    fn add(&mut self, file: &'a Node, folder_season: i32) {
        let (mut s, e, named) = ep_parts(stem(&file.name));
        if !named && folder_season > 0 {
            s = folder_season;
        }
        if e == 0 {
            self.unnumbered.entry(s.max(1)).or_default().push(file);
        } else {
            let title = format!("Episode {e}");
            self.numbered.entry(s).or_default().push((e, title, file));
        }
    }

    /// Videos whose number couldn't be read go after the numbered ones, never dropped.
    fn number_the_rest(&mut self) {
        for (s, mut files) in std::mem::take(&mut self.unnumbered) {
            files.sort_by(|a, b| a.name.cmp(&b.name));
            let eps = self.numbered.entry(s).or_default();
            let mut next = eps.iter().map(|e| e.0).max().unwrap_or(0).max(0);
            for file in files {
                next += 1;
                let mut title = clean(stem(&file.name));
                if title.is_empty() {
                    title = format!("Episode {next}");
                }
                eps.push((next, title, file));
            }
        }
    }
}

fn show(root: &Path, d: &Node, beside: &mut Beside) -> Option<Show> {
    let (title, year) = split_title_year(&d.name);
    let mut found = Episodes::default();
    found.find(d, 0);
    found.number_the_rest();
    let mut seasons: Vec<Season> = Vec::new();
    for (number, mut eps) in found.numbered {
        eps.sort_by_key(|e| e.0);
        let episode = |(episode, title, file): (i32, String, &Node)| Video {
            season: number,
            episode,
            ..beside.video(root, file, title)
        };
        seasons.push(Season {
            id: path_id(&format!("{}#s{number}", d.path)),
            number,
            episodes: eps.into_iter().map(episode).collect(),
        });
    }
    seasons.sort_by_key(|s| (s.number == 0, s.number));
    (!seasons.is_empty()).then(|| Show {
        id: path_id(&d.path),
        title,
        year,
        folder: d.path.clone(),
        seasons,
    })
}

/// What lies beside the videos, each folder listed once.
#[derive(Default)]
struct Beside(HashMap<PathBuf, Vec<(String, bool)>>);

impl Beside {
    fn video(&mut self, root: &Path, n: &Node, title: String) -> Video {
        let file = root.join(&n.path);
        let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
        let there = self.0.entry(dir).or_insert_with_key(|dir| list_dir(dir));
        Video {
            id: path_id(&n.path),
            title,
            year: 0,
            season: 0,
            episode: 0,
            added: n.added,
            size: n.size,
            subs: sidecar_subs(&file, there),
            file,
            rel: n.path.clone(),
        }
    }
}

/// A folder's entries, sorted by name : (name, is a folder).
fn list_dir(dir: &Path) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
                return None;
            }
            let n = e.file_name().to_str()?.to_string();
            Some((n, ft.is_dir()))
        })
        .collect();
    v.sort();
    v
}

fn sub_mime(ext: &str) -> Option<&'static str> {
    match ext {
        "srt" => Some("application/x-subrip"),
        "ass" | "ssa" => Some("text/x-ssa"),
        "vtt" => Some("text/vtt"),
        _ => None,
    }
}

/// `<video name>[.lang][.forced][.sdh].srt|.vtt|.ass|.ssa` files beside a video.
pub fn sidecar_subs(video: &Path, ents: &[(String, bool)]) -> Vec<Sub> {
    let dir = video.parent().unwrap_or(Path::new(""));
    let name = video.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let base = stem(name);
    let mut out = Vec::new();
    for (n, is_dir) in ents {
        let e = ext(n);
        let Some(mime) = sub_mime(&e) else { continue };
        if *is_dir || !n.starts_with(&format!("{base}.")) {
            continue;
        }
        let mut s = Sub {
            lang: String::new(),
            label: String::new(),
            mime,
            forced: false,
            file: dir.join(n),
        };
        let tags = &n[base.len()..n.len() - e.len() - 1];
        for tag in tags.trim_matches('.').split('.') {
            let t = tag.to_lowercase();
            if t == "forced" {
                s.forced = true;
            } else if t == "sdh" || t == "cc" || t == "hi" {
                s.label = "SDH".into();
            } else if !lang_name(&t).is_empty() {
                s.lang = t;
            }
        }
        let mut label = match lang_name(&s.lang) {
            "" => "Subtitles".to_string(),
            l => l.to_string(),
        };
        if !s.label.is_empty() {
            label += &format!(" {}", s.label);
        }
        if s.forced {
            label += " (forced)";
        }
        s.label = label;
        out.push(s);
    }
    out
}
