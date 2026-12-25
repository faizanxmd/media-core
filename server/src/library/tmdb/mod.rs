//! What TMDB knows about films and shows: names, texts, artwork, episodes.
//!
//! `searching` finds a title, `describing` turns TMDB's answers into the details the apps show,
//! and `keeping` holds on to those of everything in the library. Artwork is kept as files.

mod describing;
mod keeping;
mod searching;

pub use keeping::tmeta;
pub(super) use keeping::{details_in, keep_details_in, keep_match_in, match_in, of_a_show};

use super::Library;
use crate::disk::save_whole;
use crate::web;
use shared::json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long what somebody looked up is remembered, and how much of it.
const REMEMBER: Duration = Duration::from_secs(3600);
const REMEMBER_AT_MOST: usize = 256;

pub struct Tmdb {
    /// Its details are kept here (`keeping`).
    library: Arc<Library>,
    /// The artwork: `<state>/tmdb/img`.
    artwork: PathBuf,
    key: String,
    api_base: String,
    img_base: String,
    /// Requests that got no answer since `take_failures` last looked.
    failures: AtomicUsize,
    /// Answers for the web page, by what was asked.
    lately: Mutex<HashMap<String, (Value, Instant)>>,
}

impl Tmdb {
    pub fn new(state_dir: &Path, key: String, library: Arc<Library>) -> Tmdb {
        Tmdb {
            library,
            artwork: state_dir.join("tmdb/img"),
            key,
            api_base: "https://api.themoviedb.org/3".into(),
            img_base: "https://image.tmdb.org/t/p".into(),
            failures: AtomicUsize::new(0),
            lately: Mutex::default(),
        }
    }

    /// Asks elsewhere, for tests.
    pub fn with_bases(mut self, api_base: impl Into<String>, img_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self.img_base = img_base.into().trim_end_matches('/').to_string();
        self
    }

    /// How many requests failed (no answer, or not JSON) since the last call.
    pub fn take_failures(&self) -> usize {
        self.failures.swap(0, Ordering::Relaxed)
    }

    /// A picture's file here, fetched the first time.
    pub fn fetch_image(&self, size: &str, file: &str) -> Option<PathBuf> {
        let kept = self.artwork.join(format!("{size}_{file}"));
        if !kept.is_file() {
            // What TMDB calls a 1080p backdrop.
            let theirs = match size {
                "w1920" => "w1920_and_h1080_bestv2",
                same => same,
            };
            let url = format!("{}/{theirs}/{file}", self.img_base);
            let bytes = web::ask(&url).answer().ok().filter(|b| !b.is_empty())?;
            save_whole(&kept, &bytes).ok()?;
        }
        Some(kept)
    }

    /// None when TMDB didn't answer.
    fn ask(&self, path: &str, params: &[(&str, &str)]) -> Option<Value> {
        // A v4 token goes in a header, a v3 key in the address.
        let token = self.key.len() > 40;
        let key = ("api_key", self.key.as_str());
        let params = params.iter().chain((!token).then_some(&key));
        let params: Vec<String> = params
            .map(|(name, value)| format!("{name}={}", web::url_encoded(value)))
            .collect();
        let url = format!("{}{path}?{}", self.api_base, params.join("&"));
        let mut question = web::ask(&url);
        if token {
            question = question.key(&self.key);
        }
        let answer = question.json().ok();
        if answer.is_none() {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
        answer
    }

    /// The answer to `question` if it was asked lately, else what `find` says, remembered.
    fn remembered(&self, question: String, find: impl FnOnce() -> Option<Value>) -> Option<Value> {
        if let Some((answer, at)) = self.lately().get(&question) {
            if at.elapsed() < REMEMBER {
                return Some(answer.clone());
            }
        }
        // Without the lock: others needn't wait for TMDB too.
        let answer = find()?;
        let mut lately = self.lately();
        if lately.len() >= REMEMBER_AT_MOST {
            let oldest = lately.iter().min_by_key(|(_, (_, at))| *at);
            if let Some(oldest) = oldest.map(|(question, _)| question.clone()) {
                lately.remove(&oldest);
            }
        }
        lately.insert(question, (answer.clone(), Instant::now()));
        Some(answer)
    }

    fn lately(&self) -> MutexGuard<'_, HashMap<String, (Value, Instant)>> {
        self.lately.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The name and date of a film or show (TMDB calls them differently).
fn name_and_date(v: &Value) -> (&str, &str) {
    if v.get("title").is_some() || v.get("release_date").is_some() {
        (v.s("title"), v.s("release_date"))
    } else {
        (v.s("name"), v.s("first_air_date"))
    }
}

fn year_of(date: &str) -> Option<i64> {
    date.get(..4)?.parse().ok().filter(|&y| y > 1800)
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).map(Value::arr).unwrap_or_default()
}

/// Puts down only what there is something to say about.
trait Note {
    fn text(&mut self, key: &str, text: &str);
    fn number(&mut self, key: &str, n: f64);
    fn all(&mut self, key: &str, list: Vec<Value>);
}

impl Note for Value {
    fn text(&mut self, key: &str, text: &str) {
        if !text.is_empty() {
            self.push(key, text);
        }
    }
    fn number(&mut self, key: &str, n: f64) {
        if n > 0.0 {
            self.push(key, n);
        }
    }
    fn all(&mut self, key: &str, list: Vec<Value>) {
        if !list.is_empty() {
            self.push(key, list);
        }
    }
}
