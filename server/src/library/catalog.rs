//! The library as the apps see it: films, shows, seasons and episodes, read from
//! `Movies/<Title> (<Year>)/…` and `TV Shows/<Show>/Season NN/<Show> - S01E01.ext`.
//!
//! It follows the first server (written in Go) rule for rule, so item ids (the first 6 bytes of the SHA-1
//! of the path inside the library), watch progress and the apps' bookmarks carry over between
//! the two servers. Folders and files whose names start with a dot are skipped, as are links.
//!
//! What the first server has learnt and saved in the state folder is read, never written: picture
//! and sound details (`mediainfo.json`) and TMDB's artwork and text (`tmdb/*.json`).

use crate::hash::{hex, sha1};
use crate::json::{self, Value};
use crate::library::names::{clean, ep_parts, lang_name, season_dir, sort_key, split_title_year};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

/// Serialises reads/writes of `<state>/mediainfo.json` between catalog scans and the
/// background active-aspect / upgrade worker.
static MEDIAINFO_LOCK: Mutex<()> = Mutex::new(());

pub const VIDEO_EXT: &[&str] = &["mkv", "mp4", "m4v", "avi", "mov", "ts", "m2ts", "webm"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Movie,
    Show,
    Season,
    Episode,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Show => "show",
            Kind::Season => "season",
            Kind::Episode => "episode",
        }
    }
}

/// A subtitle file beside a video (`Film.en.forced.srt`).
#[derive(Clone, Debug, PartialEq)]
pub struct Sub {
    pub lang: String,
    pub label: String,
    pub mime: &'static str,
    pub forced: bool,
    pub file: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub year: i32,
    pub show_id: String,
    pub show: String,
    pub season: i32,
    pub episode: i32,
    /// Unix seconds: the file's time; for shows and seasons their newest episode's.
    pub added: i64,
    pub size: i64,
    /// Picture and sound details, as the first server cached them (`MInfo`).
    pub info: Option<Value>,
    pub subs: Vec<Sub>,
    /// Seconds, from the file's chapters or, without them, found by listening (`markers`).
    pub intro: Option<(f64, f64)>,
    pub credits: Option<(f64, f64)>,
    pub count: usize,
    /// TMDB's text and artwork (`TMeta`).
    pub meta: Option<Value>,
    /// Indexes into the catalog.
    pub seasons: Vec<usize>,
    pub eps: Vec<usize>,
    /// The video (films and episodes).
    pub file: Option<PathBuf>,
    /// The video's path inside the library, `/`-separated (films and episodes).
    pub rel: String,
    /// The film's or show's folder inside the library (TMDB matches are kept by it).
    folder: String,
}

impl Item {
    fn new(id: String, kind: Kind, title: String) -> Item {
        Item {
            id,
            kind,
            title,
            year: 0,
            show_id: String::new(),
            show: String::new(),
            season: 0,
            episode: 0,
            added: 0,
            size: 0,
            info: None,
            subs: Vec::new(),
            intro: None,
            credits: None,
            count: 0,
            meta: None,
            seasons: Vec::new(),
            eps: Vec::new(),
            file: None,
            rel: String::new(),
            folder: String::new(),
        }
    }

    pub fn playable(&self) -> bool {
        self.file.is_some()
    }

    pub fn folder(&self) -> &str {
        &self.folder
    }
}

#[derive(Default)]
pub struct Catalog {
    items: Vec<Item>,
    by_id: HashMap<String, usize>,
    pub movies: Vec<usize>,
    pub shows: Vec<usize>,
}

/// An item's id: the first 6 bytes of the SHA-1 of its path in the library, in hex
/// (`pathID` in Go). Seasons are `<show folder>#s<n>`.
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

fn mtime(m: &std::fs::Metadata) -> i64 {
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
                added: mtime(&m),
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

fn season_name(n: i32) -> String {
    if n == 0 {
        "Specials".into()
    } else {
        format!("Season {n}")
    }
}

/// `TMeta`'s fields in the order Go writes them.
const TMETA: &[&str] = &[
    "tmdb", "title", "year", "overview", "tagline", "poster", "backdrop", "logo", "still",
    "rating", "genres", "cast", "director", "music", "creator", "runtime", "cert", "date",
    "studio", "status", "v",
];

/// `MInfo`'s fields in the order Go writes them.
const MINFO: &[&str] = &[
    "res",
    "hdr",
    "mbps",
    "audio",
    "vcodec",
    "tracks",
    "track_titles",
    "subs",
    "bits",
    "rate",
    "dur",
    "fps",
    "w",
    "chapters",
    "h",
    "ar",
    "container",
    "acodec",
    "acodecs",
    "vbits",
    "pgs",
];

/// An object as Go's struct would write it again: its fields in order, unknown and empty
/// ones (`omitempty`) left out.
fn as_struct(v: &Value, fields: &[&str]) -> Value {
    let empty = |x: &Value| match x {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Num(n) => *n == 0.0,
        Value::Str(s) => s.is_empty(),
        Value::Arr(a) => a.is_empty(),
        Value::Obj(_) => false,
    };
    let mut out = Value::obj();
    for f in fields {
        if let Some(x) = v.get(f).filter(|x| !empty(x)) {
            out.push(f, x.clone());
        }
    }
    out
}

/// TMDB's details in Go's `TMeta` shape.
pub fn tmeta(v: &Value) -> Value {
    as_struct(v, TMETA)
}

/// What the first server saved about the library, read once per scan.
#[derive(Default)]
struct Saved {
    /// Absolute path → (size, mtime, MInfo).
    media: HashMap<String, (i64, i64, Value)>,
    matches: HashMap<String, i64>,
    movies: HashMap<String, Value>,
    shows: HashMap<String, Value>,
    seasons: HashMap<String, Value>,
    /// Absolute path → intro and credits found by listening (`markers.json`).
    markers: HashMap<String, crate::pictures::markers::Entry>,
}

fn read_json(p: &Path) -> Option<Value> {
    json::parse(&std::fs::read_to_string(p).ok()?).ok()
}

fn as_map(v: Option<Value>) -> HashMap<String, Value> {
    match v {
        Some(Value::Obj(m)) => m.into_iter().collect(),
        _ => HashMap::new(),
    }
}

fn tmetas(v: Option<Value>) -> HashMap<String, Value> {
    as_map(v)
        .into_iter()
        .filter(|(_, m)| matches!(m, Value::Obj(_)))
        .map(|(k, m)| (k, as_struct(&m, TMETA)))
        .collect()
}

impl Saved {
    fn read(state: Option<&Path>, derived: Option<&Path>) -> Saved {
        let Some(st) = state else {
            return Saved::default();
        };
        let derived = derived.unwrap_or(st);
        let media = as_map(read_json(&derived.join("mediainfo.json")))
            .into_iter()
            .filter_map(|(k, e)| {
                let v = e.n("v") as i64;
                if v != crate::library::media_info::MI_VERSION
                    && v != crate::library::media_info::MI_LEGACY
                {
                    return None;
                }
                let info = e.get("info").filter(|i| matches!(i, Value::Obj(_)))?;
                let mut info = as_struct(info, MINFO);
                if (e.n("arv") as i64) != crate::library::media_info::AR_VERSION {
                    info.remove("ar");
                }
                Some((k, (e.n("size") as i64, e.n("mtime") as i64, info)))
            })
            .collect();
        let t = st.join("tmdb");
        Saved {
            media,
            matches: as_map(read_json(&t.join("matches.json")))
                .into_iter()
                .map(|(k, v)| (k, v.n("id") as i64))
                .collect(),
            movies: tmetas(read_json(&t.join("movies.json"))),
            shows: tmetas(read_json(&t.join("shows.json"))),
            seasons: as_map(read_json(&t.join("seasons.json"))),
            markers: crate::pictures::markers::load(derived),
        }
    }

    fn info(&self, root: &Path, rel: &str, size: i64, added: i64) -> Option<Value> {
        let abs = root.join(rel);
        let (s, m, info) = self.media.get(abs.to_str()?)?;
        (*s == size && *m == added).then(|| info.clone())
    }

    /// Intro and credits found by listening to the file, if it hasn't changed since.
    fn markers(
        &self,
        root: &Path,
        rel: &str,
        size: i64,
        added: i64,
    ) -> Option<&crate::pictures::markers::Entry> {
        let abs = root.join(rel);
        let e = self.markers.get(abs.to_str()?)?;
        (e.size == size && e.mtime == added).then_some(e)
    }
}

/// Watched-for state files: a change to any of them, or to the library's folders, means a
/// new scan (`folderSig` in Go, plus what the first server saves about the library).
pub fn signature(root: &Path, state: Option<&Path>) -> u64 {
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
    if let Some(st) = state {
        for f in [
            "mediainfo.json",
            "markers.json",
            "v2/markers.json",
            "v2/mediainfo.json",
            "tmdb/matches.json",
            "tmdb/movies.json",
            "tmdb/shows.json",
            "tmdb/seasons.json",
        ] {
            add(&st.join(f));
        }
    }
    sig
}

impl Catalog {
    /// Reads the library under `root` (and what the state folder knows about it).
    pub fn scan(root: &Path, state: Option<&Path>) -> Catalog {
        Self::scan_with_state(root, state, state)
    }

    pub(crate) fn scan_v2(root: &Path, state: Option<&Path>) -> Catalog {
        Self::scan_with_state(root, state, state.map(|s| s.join("v2")).as_deref())
    }

    fn scan_with_state(root: &Path, shared: Option<&Path>, state: Option<&Path>) -> Catalog {
        let saved = Saved::read(shared, state);
        let mut c = Catalog::default();

        let movies = scan_tree(&root.join("Movies"), "Movies");
        for d in &movies.children {
            // The biggest video in the folder is the film.
            let mut video: Option<&Node> = None;
            fn walk<'a>(n: &'a Node, video: &mut Option<&'a Node>) {
                for ch in &n.children {
                    if ch.dir {
                        walk(ch, video);
                    } else if is_video(&ch.name)
                        && !is_sample(ch)
                        && video.is_none_or(|v| ch.size > v.size)
                    {
                        *video = Some(ch);
                    }
                }
            }
            if d.dir {
                walk(d, &mut video);
            } else if is_video(&d.name) {
                video = Some(d);
            }
            let Some(v) = video else { continue };
            let name = if d.dir { &d.name[..] } else { stem(&d.name) };
            let (title, year) = split_title_year(name);
            let mut m = Item::new(path_id(&v.path), Kind::Movie, title);
            m.year = year;
            m.added = v.added;
            m.size = v.size;
            m.file = Some(root.join(&v.path));
            m.rel = v.path.clone();
            m.folder = d.path.clone();
            let i = c.add(m);
            c.movies.push(i);
        }

        let shows = scan_tree(&root.join("TV Shows"), "TV Shows");
        for d in shows.children.iter().filter(|d| d.dir) {
            let (title, year) = split_title_year(&d.name);
            let mut show = Item::new(path_id(&d.path), Kind::Show, title.clone());
            show.year = year;
            show.folder = d.path.clone();
            // season → its episodes, as (episode, title, node).
            let mut seasons: HashMap<i32, Vec<(i32, String, &Node)>> = HashMap::new();
            let mut unnumbered: HashMap<i32, Vec<&Node>> = HashMap::new();
            fn walk<'a>(
                n: &'a Node,
                hint: i32,
                seasons: &mut HashMap<i32, Vec<(i32, String, &'a Node)>>,
                unnumbered: &mut HashMap<i32, Vec<&'a Node>>,
            ) {
                for ch in &n.children {
                    if ch.dir {
                        let h = match season_dir(&ch.name) {
                            Some(s) => s,
                            None if ch.name.eq_ignore_ascii_case("Specials") => 0,
                            None => hint,
                        };
                        walk(ch, h, seasons, unnumbered);
                        continue;
                    }
                    if !is_video(&ch.name) || is_sample(ch) {
                        continue;
                    }
                    let (mut s, e, named) = ep_parts(stem(&ch.name));
                    if !named && hint > 0 {
                        s = hint;
                    }
                    if e == 0 {
                        let s = if s == 0 { 1 } else { s };
                        unnumbered.entry(s).or_default().push(ch);
                        continue;
                    }
                    seasons
                        .entry(s)
                        .or_default()
                        .push((e, format!("Episode {e}"), ch));
                }
            }
            walk(d, 0, &mut seasons, &mut unnumbered);
            // Videos whose number couldn't be read go after the numbered ones, never dropped.
            for (s, mut nodes) in unnumbered {
                nodes.sort_by(|a, b| a.name.cmp(&b.name));
                let eps = seasons.entry(s).or_default();
                let mut next = eps.iter().map(|e| e.0).max().unwrap_or(0).max(0);
                for ch in nodes {
                    next += 1;
                    let mut t = clean(stem(&ch.name));
                    if t.is_empty() {
                        t = format!("Episode {next}");
                    }
                    eps.push((next, t, ch));
                }
            }
            if seasons.is_empty() {
                continue;
            }
            let mut numbers: Vec<i32> = seasons.keys().copied().collect();
            // Specials last.
            numbers.sort_by_key(|&s| (s == 0, s));
            for s in numbers {
                let mut eps = seasons.remove(&s).unwrap_or_default();
                eps.sort_by_key(|e| e.0);
                let mut sn = Item::new(
                    path_id(&format!("{}#s{s}", d.path)),
                    Kind::Season,
                    season_name(s),
                );
                sn.show_id = show.id.clone();
                sn.show = title.clone();
                sn.season = s;
                for (e, t, node) in eps {
                    let mut ep = Item::new(path_id(&node.path), Kind::Episode, t);
                    ep.show_id = show.id.clone();
                    ep.show = title.clone();
                    ep.season = s;
                    ep.episode = e;
                    ep.added = node.added;
                    ep.size = node.size;
                    ep.file = Some(root.join(&node.path));
                    ep.rel = node.path.clone();
                    sn.added = sn.added.max(ep.added);
                    sn.size += ep.size;
                    sn.eps.push(c.add(ep));
                }
                sn.count = sn.eps.len();
                show.added = show.added.max(sn.added);
                show.size += sn.size;
                show.count += sn.count;
                show.seasons.push(c.add(sn));
            }
            let i = c.add(show);
            c.shows.push(i);
        }

        // Details, subtitles beside each video, and what TMDB said.
        let mut dirs: HashMap<PathBuf, Vec<(String, bool)>> = HashMap::new();
        let mut new_media: Vec<(String, i64, i64, Value, Option<i64>)> = Vec::new();
        for it in c.items.iter_mut() {
            let Some(file) = it.file.clone() else {
                continue;
            };
            it.info = saved.info(root, &it.rel, it.size, it.added).or_else(|| {
                let info = crate::library::media_info::probe_file(&file, it.size)?;
                if let Some(key) = file.to_str() {
                    new_media.push((key.to_string(), it.size, it.added, info.clone(), None));
                }
                Some(info)
            });
            let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
            let ents = dirs.entry(dir.clone()).or_insert_with(|| list_dir(&dir));
            it.subs = sidecar_subs(&file, ents);
            if let Some(chs) = it.info.as_ref().and_then(|i| i.get("chapters")) {
                it.intro = chapter_intro(chs.arr());
                it.credits = chapter_credits(chs.arr());
            }
            // Chapters that name them win; what listening found fills the gaps (episodes only:
            // ignore any stale v1 movie entries in markers.json).
            if it.kind == Kind::Episode {
                if let Some(m) = saved.markers(root, &it.rel, it.size, it.added) {
                    it.intro = it.intro.or(m.intro);
                    it.credits = it.credits.or(m.credits);
                }
            }
        }
        if !new_media.is_empty() {
            if let Some(st) = state {
                save_mediainfo_entries(st, &new_media);
            }
        }
        let by_title = |c: &Catalog, xs: &mut Vec<usize>| {
            xs.sort_by_cached_key(|&i| sort_key(&c.items[i].title));
        };
        let (mut m, mut s) = (std::mem::take(&mut c.movies), std::mem::take(&mut c.shows));
        by_title(&c, &mut m);
        by_title(&c, &mut s);
        c.movies = m;
        c.shows = s;
        c.attach(&saved);
        c
    }

    fn add(&mut self, it: Item) -> usize {
        let i = self.items.len();
        self.by_id.insert(it.id.clone(), i);
        self.items.push(it);
        i
    }

    /// TMDB's text and artwork, as the first server matched and saved it (`TMDB.Attach`).
    fn attach(&mut self, saved: &Saved) {
        for &m in &self.movies {
            let it = &mut self.items[m];
            if let Some(&id) = saved.matches.get(&it.folder).filter(|&&id| id > 0) {
                it.meta = saved.movies.get(&id.to_string()).cloned();
            }
        }
        for si in self.shows.clone() {
            let Some(&tid) = saved
                .matches
                .get(&self.items[si].folder)
                .filter(|&&id| id > 0)
            else {
                continue;
            };
            let seasons = self.items[si].seasons.clone();
            let season_meta = |n: i32| {
                saved
                    .seasons
                    .get(&format!("{tid}/{n}"))
                    .filter(|v| matches!(v, Value::Obj(_)))
            };
            let mut meta = saved.shows.get(&tid.to_string()).cloned();
            // TMDB's show poster is the newest season's: with one season here, show its own.
            if let (Some(m), [only]) = (meta.as_mut(), &seasons[..]) {
                let poster = season_meta(self.items[*only].season).map(|s| s.s("poster"));
                if let Some(p) = poster.filter(|p| !p.is_empty()) {
                    m.set("poster", p);
                }
            }
            self.items[si].meta = meta;
            for sn in seasons {
                let Some(sm) = season_meta(self.items[sn].season) else {
                    continue;
                };
                self.items[sn].meta = Some(as_struct(sm, TMETA));
                let eps_meta = sm.get("episodes");
                for ep in self.items[sn].eps.clone() {
                    let n = self.items[ep].episode.to_string();
                    if let Some(em) = eps_meta
                        .and_then(|e| e.get(&n))
                        .filter(|v| matches!(v, Value::Obj(_)))
                    {
                        let t = em.s("title");
                        if !t.is_empty() {
                            self.items[ep].title = t.to_string();
                        }
                        self.items[ep].meta = Some(as_struct(em, TMETA));
                    }
                }
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&Item> {
        self.by_id.get(id).map(|&i| &self.items[i])
    }

    pub fn index(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    pub fn item(&self, i: usize) -> &Item {
        &self.items[i]
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// A film or episode alone; a season's episodes; a show's, specials after the main run.
    pub fn episodes_of(&self, i: usize) -> Vec<usize> {
        let it = &self.items[i];
        match it.kind {
            Kind::Movie | Kind::Episode => vec![i],
            Kind::Season => it.eps.clone(),
            Kind::Show => {
                let (specials, main): (Vec<usize>, Vec<usize>) =
                    it.seasons.iter().partition(|&&s| self.items[s].season == 0);
                main.iter()
                    .chain(&specials)
                    .flat_map(|&s| self.items[s].eps.iter().copied())
                    .collect()
            }
        }
    }

    /// What plays after an episode (autoplay).
    pub fn next_episode(&self, i: usize) -> Option<usize> {
        let show = self.index(&self.items[i].show_id)?;
        let eps = self.episodes_of(show);
        let at = eps.iter().position(|&e| e == i)?;
        eps.get(at + 1).copied()
    }
}

/// A folder's entries, sorted by name (as Go's `os.ReadDir`): (name, is a folder).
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

/// An "Intro"/"Opening" chapter of 5 s to 4 min.
fn chapter_intro(chs: &[Value]) -> Option<(f64, f64)> {
    chs.iter().find_map(|c| {
        let t = c.s("title").to_lowercase();
        let (a, b) = (c.n("start"), c.n("end"));
        ((t.contains("intro")
            || t.contains("opening")
            || t.contains("title sequence")
            || t.contains("main title")
            || t == "op"
            || t == "theme")
            && b - a >= 5.0
            && b - a <= 240.0)
            .then_some((a, b))
    })
}

/// A "Credits"/"Ending" chapter in the last three quarters.
fn chapter_credits(chs: &[Value]) -> Option<(f64, f64)> {
    let runtime = chs.iter().map(|c| c.n("end")).fold(0.0, f64::max);
    chs.iter().find_map(|c| {
        let t = c.s("title").to_lowercase();
        let start = c.n("start");
        if t.contains("opening") || (runtime > 0.0 && start < runtime * 0.25) {
            return None;
        }
        (t.contains("credits")
            || t == "ed"
            || t.contains("ending")
            || t.contains("outro")
            || t.contains("end titles"))
        .then_some((start, c.n("end")))
    })
}

/// Reads `<state>/mediainfo.json` as a raw key → entry map.
pub(crate) fn read_mediainfo_map(state: &Path) -> HashMap<String, Value> {
    let _g = MEDIAINFO_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    as_map(read_json(&state.join("mediainfo.json")))
}

/// Atomically merges `MInfo` entries into `<state>/mediainfo.json`.
/// When `arv` is `Some`, records the active-aspect detection version alongside the entry.
pub(crate) fn save_mediainfo_entries(
    state: &Path,
    entries: &[(String, i64, i64, Value, Option<i64>)],
) {
    let _g = MEDIAINFO_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = state.join("mediainfo.json");
    let mut map = as_map(read_json(&path));
    for (k, size, mtime, info, arv) in entries {
        let mut e = Value::obj();
        e.push("size", *size);
        e.push("mtime", *mtime);
        e.push("info", info.clone());
        e.push("v", crate::library::media_info::MI_VERSION);
        if let Some(v) = arv {
            e.push("arv", *v);
        }
        map.insert(k.clone(), e);
    }
    let mut pairs: Vec<(String, Value)> = map.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let raw = Value::Obj(pairs).to_json();
    let _ = write_atomic_private(&path, raw.as_bytes());
}

/// Atomically writes `data` to `path` with mode `0600` (on Unix), using a unique temp file
/// and `sync_all()` before renaming so concurrent writers never collide and power loss never
/// leaves a truncated state file.
pub(crate) fn write_atomic_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp = path.with_file_name(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = write_private_file(&tmp, data).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn write_private_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut f = std::fs::File::create(path)?;
    f.write_all(data)?;
    f.sync_all()
}
