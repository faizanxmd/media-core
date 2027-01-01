//! Which film each file of the account is, and what is in it. Files there have only a name,
//! often a messy or foreign one: TMDB gives the title and poster, the file's own header the
//! picture and sound. What was found is remembered in `torbox-enrich.json`.

use crate::disk::save_whole;
use crate::library::media_info::AR_VERSION;
use crate::library::names::guess_release;
use crate::library::{TitleHint, TitleKind};
use crate::torbox::account::TorrentFile;
use crate::torbox::opening::media_of;
use crate::torbox::{TorBox, Torrent};
use shared::bytes::Who;
use shared::container::{self, OPEN_CHUNK};
use shared::json::{self, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Smaller videos are samples.
const A_FILM: u64 = 50 << 20;
/// Files looked into at once, of those nobody asked for.
const AT_ONCE: usize = 2;
/// A file that keeps something unknown is looked into again after this long, then after twice
/// as long each time, up to a day.
const AGAIN: Duration = Duration::from_secs(60);
const AGAIN_AT_MOST: Duration = Duration::from_secs(24 * 3600);

const ENGLISH_NAME: &str = r#"Extract the clean official English movie title and 4-digit release year from a torrent filename (translate foreign titles like Russian/Japanese/French/Hindi into their official English TMDB title). Return ONLY JSON: {"title":"English Title","year":2016}"#;

/// A film or an episode in the account.
#[derive(Clone)]
pub struct Video {
    pub torrent: u64,
    pub file: u64,
    pub file_name: String,
    /// As far as the file's name tells.
    pub title: String,
    pub year: i32,
    /// An episode: `title` and `year` are its show's.
    pub episode: bool,
}

impl Video {
    fn id(&self) -> String {
        format!("tb_{}_{}", self.torrent, self.file)
    }

    fn kind(&self) -> TitleKind {
        match self.episode {
            true => TitleKind::Show,
            false => TitleKind::Movie,
        }
    }

    /// The films and episodes in a torrent, by what their names say.
    pub fn all_in(t: &Torrent) -> Vec<Video> {
        let a_film = |size| size == 0 || size >= A_FILM;
        let pack = guess_release(&t.name);
        let files = t.files.iter().filter(|f| f.is_video && a_film(f.size));
        let video = |f: &TorrentFile| {
            let name = match f.short_name.as_str() {
                "" => &t.name,
                name => name,
            };
            let guess = guess_release(name);
            let names = [
                if pack.show { pack.title.as_str() } else { "" },
                guess.title.as_str(),
            ];
            let title = names.into_iter().find(|t| !t.is_empty());
            Video {
                torrent: t.id,
                file: f.id,
                file_name: name.into(),
                title: title.unwrap_or(name).into(),
                year: match pack.year {
                    year if pack.show && year > 0 => year,
                    _ => guess.year,
                },
                episode: pack.show || (guess.show && guess.episode > 0),
            }
        };
        files.map(video).collect()
    }
}

/// What was found out about one.
#[derive(Clone, Debug, Default, PartialEq)]
struct Found {
    title: Option<String>,
    year: i32,
    tmdb: Option<Value>,
    media: Option<Value>,
    /// `title`, `year` and `tmdb` are a show's.
    show: bool,
    /// `AR_VERSION` when the shape of its picture was measured (0: not yet).
    shape: i64,
}

/// What was found out about all of them, by `Video::id`.
#[derive(Default)]
pub struct Recognized {
    path: Option<PathBuf>,
    found: Mutex<HashMap<String, Found>>,
    /// Those being looked into now.
    looking: Mutex<HashSet<String>>,
    /// Those a look left something unknown of: when to look again, and how long that wait is.
    later: Mutex<HashMap<String, (Instant, Duration)>>,
}

impl Recognized {
    pub fn load(path: Option<PathBuf>) -> Recognized {
        let saved = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
        let saved = saved.and_then(|text| json::parse(&text).ok());
        let saved = saved.iter().flat_map(Value::members);
        Recognized {
            path,
            found: Mutex::new(saved.map(|(id, v)| (id.clone(), Found::read(v))).collect()),
            looking: Mutex::default(),
            later: Mutex::default(),
        }
    }

    fn found(&self) -> MutexGuard<'_, HashMap<String, Found>> {
        self.found.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn looking(&self) -> MutexGuard<'_, HashSet<String>> {
        self.looking.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn later(&self) -> MutexGuard<'_, HashMap<String, (Instant, Duration)>> {
        self.later.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn is_due(&self, id: &str) -> bool {
        let later = self.later().get(id).copied();
        later.is_none_or(|(at, _)| Instant::now() >= at)
    }

    fn put_off(&self, id: &str) {
        let mut later = self.later();
        let last = later.get(id).map(|&(_, wait)| wait);
        let wait = last.map_or(AGAIN, |wait| (wait * 2).min(AGAIN_AT_MOST));
        later.insert(id.into(), (Instant::now() + wait, wait));
    }

    fn of(&self, video: &Video) -> Found {
        let found = self.found().get(&video.id()).cloned().unwrap_or_default();
        if found.show == video.episode {
            return found;
        }
        // An episode that was looked up as a film: only what is in the file still holds.
        Found {
            media: found.media,
            show: video.episode,
            ..Found::default()
        }
    }

    /// The details of a film whose shape is still to be measured, when it is time to.
    pub(super) fn unmeasured(&self, video: &Video) -> Option<Value> {
        let film = self.of(video);
        let due = film.shape != AR_VERSION && self.is_due(&shape_of(video));
        film.media.filter(|_| due)
    }

    /// `ratio`: none when the whole frame is picture.
    pub(super) fn measured(&self, video: &Video, ratio: Option<f64>) {
        let mut film = self.of(video);
        let Some(media) = &mut film.media else { return };
        media.remove("ar");
        if let Some(ratio) = ratio {
            media.push("ar", ratio);
        }
        film.shape = AR_VERSION;
        self.remember(video.id(), film);
        self.later().remove(&shape_of(video));
    }

    pub(super) fn measure_later(&self, video: &Video) {
        self.put_off(&shape_of(video));
    }

    fn remember(&self, id: String, film: Found) {
        let mut found = self.found();
        if found.get(&id) == Some(&film) || film == Found::default() {
            return;
        }
        found.insert(id, film);
        let mut all = Value::obj();
        for (id, film) in found.iter() {
            all.push(id, film.to_json());
        }
        // Saved before the next one is let in: an older list never replaces a newer one.
        if let Some(path) = &self.path {
            let _ = save_whole(path, all.to_json().as_bytes());
        }
    }
}

/// What a film's shape is put off as: its other details have their own time.
fn shape_of(video: &Video) -> String {
    format!("{} shape", video.id())
}

impl TorBox {
    /// What is known of each film and episode of the account, by id. Those that aren't fully
    /// known yet are looked into meanwhile, a few at a time, and ever less often.
    pub fn title_hints(self: &Arc<TorBox>) -> HashMap<String, TitleHint> {
        let mut hints = HashMap::new();
        for video in self.videos() {
            let id = video.id();
            let found = self.recognized.of(&video);
            if !self.all_known(&found) && self.recognized.is_due(&id) {
                self.recognize(video, None);
            }
            if found != Found::default() {
                hints.insert(id, found.hint());
            }
        }
        hints
    }

    fn all_known(&self, film: &Found) -> bool {
        film.media.is_some() && (film.tmdb.is_some() || self.tmdb.is_none())
    }

    fn videos(&self) -> Vec<Video> {
        let all = self.account.torrents().unwrap_or_default();
        let ready = all.iter().filter(|t| t.ready);
        ready.flat_map(Video::all_in).collect()
    }

    /// Remembers what whoever chose this film already knows of it, so that it comes into the
    /// library with its title and poster. Waits for TMDB.
    pub fn introduce(&self, video: &Video, tmdb_id: Option<i64>, media: Option<Value>) {
        let mut film = self.recognized.of(video);
        film.title.get_or_insert_with(|| video.title.clone());
        if film.year == 0 {
            film.year = video.year;
        }
        if let (None, Some(tmdb), Some(_)) = (&film.tmdb, &self.tmdb, tmdb_id) {
            film.matched(tmdb.meta_for(video.kind(), &video.title, video.year, tmdb_id));
        }
        film.media = film.media.or(media);
        self.recognized.remember(video.id(), film);
    }

    /// Looks into a film on a thread of its own. One that somebody just chose, whose
    /// `tmdb_id` is known, doesn't wait its turn.
    pub fn recognize(self: &Arc<TorBox>, video: Video, tmdb_id: Option<i64>) {
        let id = video.id();
        {
            let mut looking = self.recognized.looking();
            let full = looking.len() >= AT_ONCE || self.someone_watches();
            if (full && tmdb_id.is_none()) || !looking.insert(id.clone()) {
                return;
            }
        }
        let me = self.clone();
        let look = move || {
            let id = video.id();
            let mut film = me.recognized.of(&video);
            if film.tmdb.is_none() || tmdb_id.is_some() {
                me.find_title(&video, tmdb_id, &mut film);
            }
            if film.media.is_none() && !me.someone_watches() {
                film.media = me.read_header(&video);
            }
            if me.all_known(&film) {
                me.recognized.later().remove(&id);
            } else {
                me.recognized.put_off(&id);
            }
            me.recognized.remember(id.clone(), film);
            me.recognized.looking().remove(&id);
        };
        let thread = std::thread::Builder::new().name("torbox-enrich".into());
        if thread.spawn(look).is_err() {
            self.recognized.looking().remove(&id);
        }
    }

    fn find_title(&self, video: &Video, tmdb_id: Option<i64>, film: &mut Found) {
        let on_tmdb = |(title, year): &(String, i32)| {
            let tmdb = self.tmdb.as_ref()?;
            tmdb.meta_for(video.kind(), title, *year, tmdb_id)
        };
        let mut name = (video.title.clone(), video.year);
        if tmdb_id.is_some() {
            return film.matched(on_tmdb(&name));
        }
        // TMDB hardly ever finds a foreign name, so that one is translated first.
        let foreign = !video.title.is_ascii() || !video.file_name.is_ascii();
        if let Some(english) = foreign.then(|| self.english_name(video)).flatten() {
            (film.title, film.year) = (Some(english.0.clone()), english.1);
            name = english;
        }
        let mut found = on_tmdb(&name);
        if found.is_none() && !foreign && self.tmdb.is_some() {
            found = self.english_name(video).as_ref().and_then(on_tmdb);
        }
        film.matched(found);
    }

    fn english_name(&self, video: &Video) -> Option<(String, i32)> {
        let named = format!("Filename: {}\nGuessed: {}", video.file_name, video.title);
        let ai = self.ai.as_ref().filter(|_| self.preferences.ai_allowed())?;
        let said = ai.ask(ENGLISH_NAME, &named, 512, 20).ok()?;
        let title = Some(said.s("title").trim()).filter(|t| !t.is_empty())?;
        let year = Some(said.n("year") as i32).filter(|&y| y > 0);
        Some((title.into(), year.unwrap_or(video.year)))
    }

    fn read_header(&self, video: &Video) -> Option<Value> {
        let bytes = self
            .open(video.torrent, video.file, None, Who::Looking)
            .ok()?;
        let film = container::open_with_chunk(bytes.src.clone(), OPEN_CHUNK);
        let size = bytes.src.len().unwrap_or_default();
        let media = film.map(|f| media_of(f.as_ref(), &video.file_name, size));
        bytes.src.cancel();
        media.ok()
    }
}

impl Found {
    /// It is this film of TMDB's.
    fn matched(&mut self, tmdb: Option<Value>) {
        let Some(it) = tmdb else { return };
        if !it.s("title").is_empty() {
            self.title = Some(it.s("title").into());
        }
        if it.n("year") > 0.0 {
            self.year = it.n("year") as i32;
        }
        self.tmdb = Some(it);
    }

    fn hint(self) -> TitleHint {
        let tmdb = self.tmdb.as_ref();
        let named = tmdb.map(|t| t.s("title").trim()).filter(|t| !t.is_empty());
        TitleHint {
            title: named.map(str::to_string).or(self.title),
            year: self.year,
            tmdb_id: tmdb.map(|t| t.n("tmdb") as i64).filter(|&id| id > 0),
            metadata: self.tmdb,
            mediainfo: self.media,
        }
    }

    fn read(v: &Value) -> Found {
        let title = v.s("title").trim();
        Found {
            title: (!title.is_empty()).then(|| title.into()),
            year: v.n("year") as i32,
            tmdb: v.get("tmdb").cloned(),
            media: v.get("media").cloned(),
            show: v.get("show").and_then(Value::bool) == Some(true),
            shape: v.n("shape") as i64,
        }
    }

    fn to_json(&self) -> Value {
        let mut o = Value::obj();
        if let Some(title) = &self.title {
            o.push("title", title.as_str());
        }
        if self.year > 0 {
            o.push("year", self.year);
        }
        for (name, part) in [("tmdb", &self.tmdb), ("media", &self.media)] {
            if let Some(part) = part {
                o.push(name, part.clone());
            }
        }
        if self.show {
            o.push("show", true);
        }
        if self.shape > 0 {
            o.push("shape", self.shape);
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_film_is_measured_once_even_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("recognizing-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("found.json");
        let open = || Recognized::load(Some(path.clone()));
        let film = Video {
            torrent: 1,
            file: 2,
            file_name: "Copper.Sky.2022.mkv".into(),
            title: "Copper Sky".into(),
            year: 2022,
            episode: false,
        };
        let all = open();
        assert!(all.unmeasured(&film).is_none(), "nothing is known of it");
        let mut media = Value::obj();
        media.push("w", 3840);
        let found = Found {
            media: Some(media),
            ..Found::default()
        };
        all.remember(film.id(), found);
        let all = open();
        assert!(all.unmeasured(&film).is_some());
        all.measure_later(&film);
        assert!(all.unmeasured(&film).is_none(), "not again right away");
        all.measured(&film, Some(2.39));
        let all = open();
        assert!(all.unmeasured(&film).is_none());
        let media = all.of(&film).media.unwrap();
        assert_eq!((media.n("w"), media.n("ar")), (3840.0, 2.39));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
