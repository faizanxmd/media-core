//! Decides which film gets its scrub pictures next, and makes them, one film at a time.
//!
//! The film being watched comes first: its bytes are on their way anyway. The others wait
//! until nobody watches. Films on disk are read there; films at TorBox only through the
//! cache, and only when they have an index (never a whole film over the internet to find
//! its key pictures).

use crate::app::App;
use crate::library::folder::path_id;
use crate::library::{Library, ThumbJob};
use crate::pictures::capture::{self, Capture};
use crate::pictures::making::{self, Outcome, BATCH};
use crate::pictures::strip::{self, strip_path};
use crate::pictures::unfinished::{self, Progress};
use crate::playing::films::{Bytes, Place};
use crate::unix_now;
use shared::bytes::Who;
use shared::container::OPEN_CHUNK;
use shared::json::Value;
use shared::Error;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// When to try a film again: it only stopped coming, or it can't be done.
const SOON: Duration = Duration::from_secs(20);
const NOT_SOON: Duration = Duration::from_secs(3600);
/// Films remembered for the playback health page.
const NOTES: usize = 64;

/// The server's scrub pictures: where they are, and who is working on them.
pub struct ScrubPictures {
    /// None without a state folder: then none are made.
    dir: Option<PathBuf>,
    /// Takes pictures along while a film from TorBox plays.
    pub capture: Capture,
    working: Mutex<()>,
    /// Films that didn't work out, and until when they are left alone.
    resting: Mutex<HashMap<String, Instant>>,
    notes: Mutex<HashMap<String, Note>>,
}

/// What happened last with a film's strip.
#[derive(Clone, Debug, Default)]
struct Note {
    source: &'static str,
    state: &'static str,
    /// How often it had to stop.
    yields: u32,
    error: Option<String>,
    /// The pictures of a finished strip.
    made: usize,
    /// Unix seconds.
    at: i64,
}

impl ScrubPictures {
    pub fn new(v2_dir: Option<PathBuf>, library: &Arc<Library>) -> ScrubPictures {
        let (known, finished) = (library.clone(), library.clone());
        let hooks = capture::Hooks {
            known: Box::new(move |id| known.get_file(id).ok().flatten().is_some()),
            finished: Box::new(move |id, pictures| {
                let _ = finished.set_thumb_count(id, pictures as i64);
            }),
        };
        ScrubPictures {
            capture: Capture::new(v2_dir.clone(), capture::Options::default(), hooks),
            dir: v2_dir,
            working: Mutex::default(),
            resting: Mutex::default(),
            notes: Mutex::default(),
        }
    }

    /// True for a film the library knows whose strip isn't finished.
    pub fn wanted(&self, file_id: Option<&str>) -> bool {
        let strip = file_id.zip(self.dir.as_ref());
        strip.is_some_and(|(id, dir)| !strip_path(dir, id).exists())
    }

    fn note(&self, film: &ThumbJob, state: &'static str, change: impl FnOnce(&mut Note)) {
        let mut notes = lock(&self.notes);
        if notes.len() >= NOTES && !notes.contains_key(&film.file_id) {
            let oldest = notes.iter().min_by_key(|(_, n)| n.at);
            if let Some(id) = oldest.map(|(id, _)| id.clone()) {
                notes.remove(&id);
            }
        }
        let note = notes.entry(film.file_id.clone()).or_default();
        note.source = match film.place {
            Place::TorBox { .. } => "cloud",
            Place::Disk(_) => "local",
        };
        note.state = state;
        note.at = unix_now();
        change(note);
    }

    /// What is being made, what waits and what went wrong, for the playback health page.
    pub fn report(&self) -> Value {
        let mut on_disk = HashMap::new();
        let folder = self.dir.iter().map(|d| d.join("thumbs"));
        for entry in folder.flat_map(std::fs::read_dir).flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "part") {
                on_disk.extend(unfinished::progress(&path).map(|p| (p.file_id.clone(), p)));
            }
        }
        let notes = lock(&self.notes).clone();
        let known = notes.into_iter().map(|(id, note)| {
            let progress = on_disk.remove(&id);
            (id, note, progress)
        });
        let mut films: Vec<_> = known.collect();
        // Begun before the server started again.
        films.extend(on_disk.into_iter().map(|(id, progress)| {
            let note = Note {
                source: "unknown",
                state: "checkpointed",
                at: progress.saved_at.unwrap_or(0),
                ..Note::default()
            };
            (id, note, Some(progress))
        }));
        films.sort_by_key(|(_, note, _)| std::cmp::Reverse(note.at));
        films.truncate(32);
        let films = films
            .iter()
            .map(|(id, n, p)| self.film_json(id, n, p.as_ref()));

        let taken = self.capture.stats();
        let mut playback = Value::obj();
        playback.push("queued", taken.queued as i64);
        playback.push("dropped", taken.dropped as i64);
        playback.push("saved", taken.saved as i64);
        playback.push("undecoded", taken.undecoded as i64);
        playback.push("finished", taken.finished as i64);
        playback.push("skipped", taken.skipped as i64);
        let mut out = Value::obj();
        out.push("jobs", films.collect::<Vec<_>>());
        out.push("playback_capture", playback);
        out
    }

    fn film_json(&self, id: &str, note: &Note, progress: Option<&Progress>) -> Value {
        let (done, total, pictures) = match progress {
            Some(p) => (p.done, p.total, p.pictures),
            None => (note.made, note.made, note.made),
        };
        let mut o = Value::obj();
        o.push("file_id", id);
        o.push("source", note.source);
        o.push("state", note.state);
        o.push("done", done as i64);
        o.push("total", total as i64);
        o.push("frames", pictures as i64);
        o.push("partial_available", progress.is_some() && pictures > 0);
        if note.yields > 0 {
            o.push("yields", note.yields as i64);
        }
        let finished = (note.made > 0).then_some(note.at);
        if let Some(at) = progress.and_then(|p| p.saved_at).or(finished) {
            o.push("last_progress_at", at);
        }
        if let Some(why) = &note.error {
            o.push("last_error", why.as_str());
        }
        let until = lock(&self.resting).get(id).copied();
        if let Some(left) = until.and_then(|u| u.checked_duration_since(Instant::now())) {
            o.push("retry_at", unix_now() + left.as_secs() as i64);
        }
        o.push("updated_at", note.at);
        o
    }
}

/// Makes the strips that are missing until `stop`. Returns how many it finished.
pub fn make_missing(app: &App, stop: &dyn Fn() -> bool) -> usize {
    let scrub = &app.scrub;
    let Some(dir) = &scrub.dir else {
        return 0;
    };
    let _one_at_a_time = lock(&scrub.working);
    lock(&scrub.resting).retain(|_, until| *until > Instant::now());
    let mut films = being_watched(app);
    if !app.activity.should_yield_background() {
        let enough = lock(&scrub.resting).len() + 32;
        films.extend(app.library.files_needing_thumbs(enough).unwrap_or_default());
    }
    let mut finished = 0;
    for film in films {
        let id = &film.file_id;
        let key = app.film(film.place.clone()).key;
        let watched = || {
            app.activity
                .active_sessions()
                .iter()
                .any(|s| s.file_key == key)
        };
        let in_the_way = || stop() || app.activity.should_yield_background() && !watched();
        if in_the_way() {
            break;
        }
        if lock(&scrub.resting).contains_key(id) {
            continue;
        }
        if let Some(pictures) = strip::count_at(&strip_path(dir, id)) {
            let _ = app.library.set_thumb_count(id, pictures as i64);
            continue;
        }
        scrub.note(&film, "running", |_| {});
        match make(app, &film, dir, &in_the_way) {
            Outcome::Done { pictures, .. } => {
                let _ = app.library.set_thumb_count(id, pictures as i64);
                scrub.note(&film, "done", |n| {
                    n.made = pictures;
                    n.error = None;
                });
                finished += 1;
            }
            Outcome::Stopped => {
                scrub.note(&film, "yielded", |n| n.yields += 1);
                break;
            }
            ended @ (Outcome::Cut(_) | Outcome::Failed(_)) => {
                let (why, rest) = match ended {
                    Outcome::Cut(why) => (why, SOON),
                    Outcome::Failed(why) => (why, NOT_SOON),
                    _ => unreachable!(),
                };
                let why = without_names(&why);
                eprintln!("core-engine: thumbs failed for {id}: {why}");
                lock(&scrub.resting).insert(id.clone(), Instant::now() + rest);
                scrub.note(&film, "failed", |n| n.error = Some(why));
            }
        }
    }
    finished
}

/// The films being watched now that have no strip yet.
fn being_watched(app: &App) -> Vec<ThumbJob> {
    let mut films: Vec<ThumbJob> = Vec::new();
    for s in app.activity.active_sessions() {
        // A film in the library folder is known by its path there, one at TorBox by its id.
        let known = app.library.by_app_id(&path_id(&s.file_key)).ok().flatten();
        let id = known.and_then(|r| r.file).map_or(s.file_key, |f| f.id);
        if let Ok(Some(film)) = app.library.file_needing_thumbs(&id) {
            if !films.contains(&film) {
                films.push(film);
            }
        }
    }
    films
}

fn make(app: &App, film: &ThumbJob, dir: &Path, stop: &dyn Fn() -> bool) -> Outcome {
    match open(app, &film.place) {
        // What is stored of the film stays held while its strip is made.
        Ok(Bytes { src, stored: _held }) => making::make(src, &film.file_id, dir, BATCH, stop),
        Err(ended) => ended,
    }
}

fn open(app: &App, place: &Place) -> Result<Bytes, Outcome> {
    let failed = |what: &str, e: Error| {
        let why = format!("{what}: {}", e.kind());
        if e.is_transient() {
            Outcome::Cut(why)
        } else {
            Outcome::Failed(why)
        }
    };
    let bytes = app.open(place, Who::Looking);
    let bytes = bytes.map_err(|e| failed("open failed", e))?;
    if !place.is_torbox() {
        return Ok(bytes);
    }
    let Some(stored) = &bytes.stored else {
        return Err(Outcome::Failed("cloud source not cached".into()));
    };
    let film = shared::container::open_with_chunk(bytes.src.clone(), OPEN_CHUNK);
    let film = film.map_err(|e| failed("reading index", e))?;
    if film.keyframes().is_empty() {
        bytes.src.cancel();
        return Err(Outcome::Failed("no keyframe index".into()));
    }
    stored.indexed(&film.keyframe_index(), film.info().duration, true);
    Ok(bytes)
}

/// Why it failed, without paths and links: the page may be shown to others.
fn without_names(why: &str) -> String {
    let hide = |w| match w {
        w if str::contains(w, ['/', '\\', '?']) => "[redacted]",
        w => w,
    };
    let words: Vec<&str> = why.split_whitespace().map(hide).collect();
    words.join(" ").chars().take(140).collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
