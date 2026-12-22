//! Clean download ingest: a link by `aria2c`, or a film from TorBox that finishes arriving
//! (`saving`) → optional `7z` unpack → atomic library placement with full rollback. Zero `ffmpeg`, zero Light copies, zero file rewrites:
//! once a file lands, it plays immediately over `core://`.

use crate::doors::auth::rand_hex;
use crate::json::{self, Value};
use crate::library::catalog::{ext, write_atomic_private, Catalog, Kind, VIDEO_EXT};
use crate::library::names::{ep_parts, guess_release, norm_title, split_title_year};
use crate::records::events::Events;
use crate::saving::aria2::Aria2;
use crate::saving::Saving;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ARCHIVE_EXT: &[&str] = &["zip", "rar", "7z"];
const SUB_EXT: &[&str] = &["srt", "vtt", "ass", "ssa"];
/// Progress-only (bytes/speed) updates are persisted at most this often to avoid 1-Hz fsync storms.
const PROGRESS_SAVE_EVERY: Duration = Duration::from_secs(30);
/// Stands in a job's `gid` when `Saving` sees to it instead of aria2.
const KEPT: &str = "kept";

#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    pub url: String,
    pub kind: String, // "movie" | "show"
    pub title: String,
    pub year: i32,
    pub season: i32,
    pub episode: i32,
    pub gid: String,
    pub state: String, // queued, downloading, paused, unpacking, placing, done, failed, cancelled
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub speed_bps: u64,
    pub error: String,
    pub placed: Vec<String>,
    pub created: i64,
    pub updated: i64,
    /// Where a fresh link can come from when the job is tried again: `torbox:<torrent>:<file>`,
    /// or "" when the link itself is the source.
    pub source: String,
}

impl Job {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("url", self.url.as_str());
        v.push("kind", self.kind.as_str());
        v.push("title", self.title.as_str());
        if self.year > 0 {
            v.push("year", self.year as i64);
        }
        if self.season > 0 {
            v.push("season", self.season as i64);
        }
        if self.episode > 0 {
            v.push("episode", self.episode as i64);
        }
        if !self.gid.is_empty() {
            v.push("gid", self.gid.as_str());
        }
        v.push("state", self.state.as_str());
        v.push("total_bytes", self.total_bytes as i64);
        v.push("done_bytes", self.done_bytes as i64);
        v.push("speed_bps", self.speed_bps as i64);
        if !self.error.is_empty() {
            v.push("error", self.error.as_str());
        }
        if !self.placed.is_empty() {
            v.push(
                "placed",
                Value::Arr(
                    self.placed
                        .iter()
                        .map(|s| Value::from(s.as_str()))
                        .collect(),
                ),
            );
        }
        v.push("created", self.created);
        v.push("updated", self.updated);
        if !self.source.is_empty() {
            v.push("source", self.source.as_str());
        }
        v
    }

    fn from_json(v: &Value) -> Option<Job> {
        let id = v.s("id").to_string();
        if id.is_empty() {
            return None;
        }
        Some(Job {
            id,
            url: v.s("url").to_string(),
            kind: v.s("kind").to_string(),
            title: v.s("title").to_string(),
            year: v.n("year") as i32,
            season: v.n("season") as i32,
            episode: v.n("episode") as i32,
            gid: v.s("gid").to_string(),
            state: v.s("state").to_string(),
            total_bytes: v.n("total_bytes") as u64,
            done_bytes: v.n("done_bytes") as u64,
            speed_bps: v.n("speed_bps") as u64,
            error: v.s("error").to_string(),
            placed: v
                .get("placed")
                .map(Value::arr)
                .unwrap_or_default()
                .iter()
                .filter_map(|x| x.str().map(str::to_string))
                .collect(),
            created: v.n("created") as i64,
            updated: v.n("updated") as i64,
            source: v.s("source").to_string(),
        })
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "queued" | "downloading" | "paused" | "unpacking" | "placing"
        )
    }

    fn is_kept(&self) -> bool {
        self.gid == KEPT
    }

    fn pollable(&self) -> bool {
        !self.gid.is_empty() && matches!(self.state.as_str(), "queued" | "downloading" | "paused")
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "failed" | "cancelled")
    }
}

pub struct NewJob {
    pub url: String,
    pub kind: String,
    pub title: String,
    pub year: i32,
    pub season: i32,
    pub episode: i32,
    /// See `Job::source`.
    pub source: String,
}

impl NewJob {
    /// What the manager asked for (`kind`, `title`, `year`, `season`, `episode`), to be
    /// fetched from `url`.
    pub fn asked(b: &Value, url: String, source: String) -> NewJob {
        NewJob {
            url,
            kind: b.s("kind").to_string(),
            title: b.s("title").to_string(),
            year: b.n("year") as i32,
            season: b.n("season") as i32,
            episode: b.n("episode") as i32,
            source,
        }
    }
}

struct Queue {
    jobs: Vec<Job>,
    // Commands run without holding the queue lock. A poll must not race
    // submission or placement against a command for the same job.
    busy: HashSet<String>,
    last_saved: Option<Instant>,
}

pub struct Filing {
    root: PathBuf,
    jobs_path: Option<PathBuf>,
    load_error: Option<String>,
    retry_save: AtomicBool,
    aria: Option<Aria2>,
    /// Films from TorBox, when there is a cache to keep them from.
    saving: Option<Saving>,
    /// Serialises atomic writes to `jobs.json` without holding `queue` across `fsync`.
    /// Lock ordering: always acquire `save_mu` before `queue`.
    save_mu: Mutex<()>,
    queue: Mutex<Queue>,
    events: Arc<Events>,
}

impl Filing {
    pub fn new(
        root: PathBuf,
        state: Option<&Path>,
        aria: Option<Aria2>,
        events: Arc<Events>,
    ) -> Filing {
        let jobs_path = state.map(|s| s.join("jobs.json"));
        let (mut loaded, load_error) = match Self::read_jobs(jobs_path.as_deref()) {
            Ok(jobs) => (jobs, None),
            Err(e) => {
                let msg = format!(
                    "Cannot read jobs.json ({e}). Repair it and restart to resume downloads."
                );
                events.add("download", &msg);
                (Vec::new(), Some(msg))
            }
        };
        // A partial move cannot safely be replayed: another source might now
        // look like the main movie. Keep both trees available for inspection.
        for j in &mut loaded {
            if matches!(j.state.as_str(), "placing" | "unpacking") {
                j.state = "failed".into();
                j.error =
                    "Import interrupted. Check the library and incoming files before retrying."
                        .into();
            }
        }
        Filing {
            root,
            jobs_path,
            load_error,
            retry_save: AtomicBool::new(false),
            aria,
            saving: None,
            save_mu: Mutex::new(()),
            queue: Mutex::new(Queue {
                jobs: loaded,
                busy: HashSet::new(),
                last_saved: None,
            }),
            events,
        }
    }

    fn read_jobs(path: Option<&Path>) -> Result<Vec<Job>, String> {
        let Some(path) = path else {
            return Ok(vec![]);
        };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.to_string()),
        };
        let root = json::parse(&text).map_err(|e| e.to_string())?;
        let Some(Value::Arr(entries)) = root.get("jobs") else {
            return Err("expected a jobs array".into());
        };
        let mut jobs = Vec::new();
        let mut ids = HashSet::new();
        for entry in entries {
            let job = Job::from_json(entry).ok_or("invalid job")?;
            if !ids.insert(job.id.clone())
                || !(job.is_finished()
                    || job.pollable()
                    || matches!(job.state.as_str(), "placing" | "unpacking"))
            {
                return Err(format!("invalid or duplicate job {}", job.id));
            }
            jobs.push(job);
        }
        Ok(jobs)
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Films from TorBox are kept from now on instead of downloaded by aria2.
    pub fn keep_films(&mut self, saving: Saving) {
        self.saving = Some(saving);
    }

    /// There is something that can download.
    pub fn works(&self) -> bool {
        self.aria.is_some() || self.saving.is_some()
    }

    pub fn aria2_ok(&self) -> bool {
        self.aria.as_ref().is_some_and(|a| a.version().is_ok())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn list(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    pub fn active_count(&self) -> usize {
        self.lock().jobs.iter().filter(|j| j.is_active()).count()
    }

    /// Queues a download via `aria2c` into `<library>/.incoming/<job_id>/`.
    pub fn add_job(&self, req: NewJob) -> Result<Job, (u16, String)> {
        let kept = self.saving.is_some() && req.source.starts_with("torbox:");
        if !kept && self.aria.is_none() {
            return Err((503, "aria2c is not configured".into()));
        }
        if req.url.trim().is_empty() && !kept {
            return Err((400, "url is required".into()));
        }
        // Only a link: what it is gets worked out from the files once they're here.
        let kind = match req.kind.as_str() {
            "movie" | "show" => req.kind.clone(),
            "" | "auto" => "auto".to_string(),
            _ => return Err((400, "kind must be movie, show or auto".into())),
        };
        let mut title = sanitize_component(&req.title);
        let mut year = req.year;
        if title.is_empty() {
            let guess = guess_release(&url_name(req.url.trim()));
            title = sanitize_component(&guess.title);
            if year == 0 {
                year = guess.year;
            }
        }
        if title.is_empty() {
            if kind != "auto" {
                return Err((400, "title is required".into()));
            }
            title = "Download".into();
        }

        if let Some(e) = self.load_error() {
            return Err((503, e.into()));
        }
        let (job, incoming) = {
            let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
            let (job, incoming, bytes) = {
                let mut g = self.lock();
                if let Some(job) = g.jobs.iter().find(|j| {
                    let same = !req.source.is_empty() && j.source == req.source;
                    j.is_active() && (same || j.url == req.url.trim())
                }) {
                    return Ok(job.clone());
                }
                let id = format!("j_{}", rand_hex(6));
                let incoming = self.incoming_dir(&id);
                std::fs::create_dir_all(&incoming).map_err(|e| (500, e.to_string()))?;
                // aria2 accepts a caller-chosen 16-digit hexadecimal GID. Record it
                // before submission so a lost reply or restart needs only tellStatus.
                let gid = loop {
                    if kept {
                        break KEPT.into();
                    }
                    let id = rand_hex(8);
                    if id != "0000000000000000" {
                        break id;
                    }
                };
                let now = unix_now();
                let job = Job {
                    id,
                    url: req.url.trim().to_string(),
                    kind,
                    title,
                    year,
                    season: req.season,
                    episode: req.episode,
                    gid,
                    state: "queued".into(),
                    total_bytes: 0,
                    done_bytes: 0,
                    speed_bps: 0,
                    error: String::new(),
                    placed: Vec::new(),
                    created: now,
                    updated: now,
                    source: req.source.clone(),
                };
                g.jobs.push(job.clone());
                // Keep the persisted queued record until the first successful poll.
                // An ambiguous RPC failure must never trigger a second addUri.
                g.busy.insert(job.id.clone());
                let bytes = serialize_jobs(&g.jobs);
                (job, incoming, bytes)
            };
            if let Err(e) = self.write_jobs_bytes(&bytes) {
                let mut g = self.lock();
                g.jobs.retain(|j| j.id != job.id);
                g.busy.remove(&job.id);
                drop(g);
                let _ = std::fs::remove_dir(&incoming);
                return Err(e);
            }
            (job, incoming)
        };
        let Some(aria) = self.aria.as_ref().filter(|_| !kept) else {
            // The next poll opens it.
            self.lock().busy.remove(&job.id);
            return Ok(job);
        };
        let result = aria.submit(&job.url, &incoming, None, Some(&job.gid));
        self.lock().busy.remove(&job.id);
        match result {
            Ok(gid) if gid == job.gid => Ok(job),
            reply => {
                let reason = reply
                    .err()
                    .unwrap_or_else(|| "unexpected download ID".into());
                self.events.add(
                    "download",
                    format!("Checking submission of {}: {reason}", job.title),
                );
                Err((
                    502,
                    format!("Checking download status after aria2 error: {reason}"),
                ))
            }
        }
    }

    /// Runs an action (`pause`, `resume`, `cancel`) on a job.
    pub fn action(&self, id: &str, act: &str) -> Result<Job, (u16, String)> {
        if !matches!(act, "pause" | "resume" | "cancel") {
            return Err((400, "unknown action (use pause, resume or cancel)".into()));
        }
        let mut g = self.lock();
        let Some(job) = g.jobs.iter().find(|j| j.id == id) else {
            return Err((404, "job not found".into()));
        };
        if !job.pollable() {
            return Err((409, "download is already being imported or finished".into()));
        }
        let (gid, kept) = (job.gid.clone(), job.is_kept());
        if !kept && self.aria.is_none() {
            return Err((503, "aria2c is not configured".into()));
        }
        if !g.busy.insert(id.to_string()) {
            return Err((409, "download command in progress".into()));
        }
        drop(g);
        let aria = self.aria.as_ref().filter(|_| !kept);
        let done = match (act, aria, &self.saving) {
            ("pause", Some(aria), _) => aria.pause(&gid),
            ("resume", Some(aria), _) => aria.unpause(&gid),
            ("cancel", Some(aria), _) => aria.remove(&gid),
            ("pause", _, Some(saving)) => {
                saving.pause(id);
                Ok(())
            }
            ("cancel", _, Some(saving)) => {
                saving.cancel(id);
                Ok(())
            }
            // The next poll carries it on.
            _ => Ok(()),
        };
        let result = done.map(|()| match act {
            "pause" => "paused",
            "resume" => "downloading",
            _ => "cancelled",
        });
        let out = {
            let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
            let (out, bytes) = {
                let mut g = self.lock();
                g.busy.remove(id);
                let state = result.map_err(|e| (502, e))?;
                let job = g
                    .jobs
                    .iter_mut()
                    .find(|j| j.id == id)
                    .expect("busy job cannot be cleared");
                job.state = state.into();
                job.updated = unix_now();
                let out = job.clone();
                let bytes = serialize_jobs(&g.jobs);
                (out, bytes)
            };
            self.write_jobs_bytes(&bytes)?;
            out
        };
        if act == "cancel" {
            let _ = std::fs::remove_dir_all(self.incoming_dir(&out.id));
            if let Some(aria) = aria {
                let _ = aria.forget_result(&out.gid);
            }
        }
        Ok(out)
    }

    /// Removes finished (`done`, `failed`, `cancelled`) jobs from the list.
    pub fn clear_finished(&self) -> Result<usize, (u16, String)> {
        if let Some(e) = self.load_error() {
            return Err((503, e.into()));
        }
        let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
        let (cleared_ids, bytes) = {
            let g = self.lock();
            let cleared_ids: HashSet<String> = g
                .jobs
                .iter()
                .filter(|j| j.is_finished())
                .map(|j| j.id.clone())
                .collect();
            if cleared_ids.is_empty() {
                return Ok(0);
            }
            let keep: Vec<_> = g
                .jobs
                .iter()
                .filter(|j| !cleared_ids.contains(&j.id))
                .cloned()
                .collect();
            (cleared_ids, serialize_jobs(&keep))
        };
        self.write_jobs_bytes(&bytes)?;
        let removed = cleared_ids.len();
        self.lock().jobs.retain(|j| !cleared_ids.contains(&j.id));
        Ok(removed)
    }

    /// Asks how the active jobs are doing and places any completed downloads into the library.
    /// Returns `true` if at least one job finished placing new files (caller should refresh catalog).
    pub fn poll_once(&self) -> bool {
        self.poll_with_refresh(|_, _| {})
    }

    /// `refresh` is told of each job whose files (paths inside the library) were just placed.
    pub(crate) fn poll_with_refresh(&self, refresh: impl Fn(&Job, &[String])) -> bool {
        // Terminal jobs have no more status polls to trigger another save.
        if self.retry_save.load(Ordering::Relaxed) && self.save_current().is_err() {
            return false;
        }
        let snapshot: Vec<_> = {
            let g = self.lock();
            g.jobs
                .iter()
                .filter(|j| j.pollable() && !g.busy.contains(&j.id))
                .cloned()
                .collect()
        };
        let mut placed_any = false;
        for job in snapshot {
            let answer = match (&self.saving, &self.aria) {
                (Some(saving), _) if job.is_kept() => {
                    Ok(saving.status(&job, &self.incoming_dir(&job.id)))
                }
                (_, Some(aria)) if !job.is_kept() => aria.tell_status(&job.gid),
                _ => continue,
            };
            let Job { id, gid, state, .. } = job;
            let st = match answer {
                Ok(st) => st,
                Err(e) if e == format!("GID {gid} is not found") => {
                    crate::saving::aria2::AriaStatus {
                        status: "error".into(),
                        error_message:
                            "Downloader no longer has this job. Incoming files were preserved."
                                .into(),
                        ..Default::default()
                    }
                }
                Err(_) => continue, // A temporary outage cannot prove that a job is gone.
            };
            let mut ready_to_place = None;
            let should_save = {
                let mut g = self.lock();
                let Some(index) = g.jobs.iter().position(|j| j.id == id) else {
                    continue;
                };
                if g.busy.contains(&id) {
                    continue;
                }
                let prev_progress;
                let meaningful;
                {
                    let job = &mut g.jobs[index];
                    // A command or another poll may have won while tellStatus was in flight.
                    if job.gid != gid || job.state != state {
                        continue;
                    }
                    let prev_state = job.state.clone();
                    let prev_error = job.error.clone();
                    prev_progress = (job.total_bytes, job.done_bytes, job.speed_bps);
                    job.total_bytes = st.total_bytes;
                    job.done_bytes = st.completed_bytes;
                    job.speed_bps = st.speed_bps;
                    job.updated = unix_now();
                    match st.status.as_str() {
                        "active" | "waiting" => job.state = "downloading".into(),
                        "paused" => job.state = "paused".into(),
                        "error" => {
                            if job.state != "failed" {
                                job.error = if st.error_message.is_empty() {
                                    "download failed".into()
                                } else {
                                    st.error_message.clone()
                                };
                                self.events
                                    .add("download", format!("{}: {}", job.title, job.error));
                            }
                            job.state = "failed".into();
                        }
                        "removed" => job.state = "cancelled".into(),
                        "complete" => {
                            job.state = "placing".into();
                            ready_to_place = Some(job.clone());
                        }
                        _ => {}
                    }
                    meaningful = job.state != prev_state
                        || job.error != prev_error
                        || ready_to_place.is_some();
                }
                let job = &g.jobs[index];
                let progress_changed =
                    (job.total_bytes, job.done_bytes, job.speed_bps) != prev_progress;
                let progress_due = progress_changed
                    && g.last_saved
                        .is_none_or(|t| t.elapsed() >= PROGRESS_SAVE_EVERY);
                meaningful || progress_due
            };
            if should_save && self.save_current().is_err() && ready_to_place.is_some() {
                // Retry on a future poll, before moving any files.
                let mut g = self.lock();
                if let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) {
                    j.state = state;
                }
                continue;
            }

            if let Some(job) = ready_to_place {
                let incoming = self.incoming_dir(&job.id);
                let result = place_downloaded_as(&self.root, &incoming, &job);
                // Clients reload the catalog immediately on seeing "done".
                if let Ok((placed, _)) = &result {
                    refresh(&job, placed);
                }
                let done = {
                    let mut g = self.lock();
                    if let Some(j) = g.jobs.iter_mut().find(|j| j.id == job.id) {
                        j.updated = unix_now();
                        match result {
                            Ok((placed, as_job)) => {
                                j.state = "done".into();
                                j.placed = placed;
                                j.kind = as_job.kind;
                                j.title = as_job.title;
                                j.year = as_job.year;
                                placed_any = true;
                            }
                            Err(e) => {
                                self.events.add("download", format!("{}: {e}", j.title));
                                j.state = "failed".into();
                                j.error = e;
                            }
                        }
                        Some(j.state == "done")
                    } else {
                        None
                    }
                };
                if let Some(done) = done {
                    if self.save_current().is_ok() && done {
                        let _ = std::fs::remove_dir_all(&incoming);
                        if let Some(aria) = self.aria.as_ref().filter(|_| !job.is_kept()) {
                            let _ = aria.forget_result(&job.gid);
                        }
                    }
                }
            }
        }
        placed_any
    }

    fn incoming_dir(&self, id: &str) -> PathBuf {
        self.root.join(".incoming").join(id)
    }

    #[cfg(test)]
    fn save_locked(&self, jobs: &[Job]) -> Result<(), (u16, String)> {
        let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
        self.write_jobs_bytes(&serialize_jobs(jobs))
    }

    fn save_current(&self) -> Result<(), (u16, String)> {
        let _save = self.save_mu.lock().unwrap_or_else(|p| p.into_inner());
        let bytes = serialize_jobs(&self.lock().jobs);
        self.write_jobs_bytes(&bytes)
    }

    fn write_jobs_bytes(&self, bytes: &[u8]) -> Result<(), (u16, String)> {
        if let Some(e) = self.load_error() {
            return Err((503, e.into()));
        }
        let Some(path) = &self.jobs_path else {
            return Ok(());
        };
        let result = write_atomic_private(path, bytes);
        self.retry_save.store(result.is_err(), Ordering::Relaxed);
        match result {
            Ok(()) => {
                self.lock().last_saved = Some(Instant::now());
                Ok(())
            }
            Err(e) => {
                let msg = format!("Cannot save jobs.json: {e}");
                eprintln!("core-engine: {msg}");
                self.events.add("download", &msg);
                Err((500, msg))
            }
        }
    }
}

fn serialize_jobs(jobs: &[Job]) -> Vec<u8> {
    let mut root = Value::obj();
    root.push("jobs", Value::Arr(jobs.iter().map(Job::to_json).collect()));
    root.to_json().into_bytes()
}

/// Unpacks any archive in `incoming` with `7z`, then atomically moves video + sidecar
/// subtitle files into the library (`Movies/` or `TV Shows/`), rolling back completely
/// if any move fails.
pub fn place_downloaded(root: &Path, incoming: &Path, job: &Job) -> Result<Vec<String>, String> {
    place_downloaded_as(root, incoming, job).map(|(placed, _)| placed)
}

/// `place_downloaded`, also giving back what the download turned out to be: for a job
/// queued with only a link (`kind` "auto"), the film or show read from the files' names.
pub fn place_downloaded_as(
    root: &Path,
    incoming: &Path,
    job: &Job,
) -> Result<(Vec<String>, Job), String> {
    let mut files = walk_files(incoming);
    let archives: Vec<PathBuf> = files
        .iter()
        .filter(|p| ARCHIVE_EXT.contains(&ext(&p.to_string_lossy()).as_str()))
        .cloned()
        .collect();
    let mut base = incoming.to_path_buf();

    if !archives.is_empty() {
        let unpack_dir = incoming.join("_unpacked");
        std::fs::create_dir_all(&unpack_dir).map_err(|e| e.to_string())?;
        let canon_unpack = unpack_dir.canonicalize().map_err(|e| e.to_string())?;
        for arc in &archives {
            // Pre-inspect archive without password prompt; reject symlinks and `..` traversal.
            let list = Command::new("7z")
                .args(["l", "-slt", "-p-"])
                .arg(arc)
                .output()
                .map_err(|e| format!("7z list failed: {e}"))?;
            // 7z exit 0 = ok, 1 = non-fatal warning (e.g. Zip64 header quirk); >=2 = fatal.
            if !matches!(list.status.code(), Some(0 | 1)) {
                return Err("7z archive inspection failed (encrypted or corrupt)".into());
            }
            let listing = String::from_utf8_lossy(&list.stdout);
            validate_7z_slt_listing(&listing)?;
            let status = Command::new("7z")
                .args(["x", "-y", "-p-", &format!("-o{}", unpack_dir.display())])
                .arg(arc)
                .output()
                .map_err(|e| format!("7z failed to start: {e}"))?;
            if !matches!(status.status.code(), Some(0 | 1)) {
                let stderr = String::from_utf8_lossy(&status.stderr);
                return Err(format!("7z unpack failed: {}", stderr.trim()));
            }
        }
        files = walk_files(&unpack_dir)
            .into_iter()
            .filter(|p| p.canonicalize().is_ok_and(|c| c.starts_with(&canon_unpack)))
            .collect();
        base = unpack_dir;
    }

    let mut videos: Vec<(PathBuf, u64)> = files
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_vid = VIDEO_EXT.contains(&ext(name).as_str());
            let sz = std::fs::metadata(p).map_or(0, |m| m.len());
            let is_sample = name.to_ascii_lowercase().contains("sample") && sz < 400_000_000;
            is_vid && !is_sample
        })
        .map(|p| {
            let sz = std::fs::metadata(p).map_or(0, |m| m.len());
            (p.clone(), sz)
        })
        .collect();

    if videos.is_empty() {
        return Err("no video files found in download".into());
    }
    // Largest first: a film's main video, and the best name to read.
    videos.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let subs: Vec<PathBuf> = files
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            SUB_EXT.contains(&ext(name).as_str())
        })
        .cloned()
        .collect();

    let mut job = job.clone();
    if job.kind != "movie" && job.kind != "show" {
        let names = names_to_read(&videos, &base, &archives, &job.url);
        identify(&mut job, &videos, &names);
    }

    let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
    let title = sanitize_component(&job.title);
    if title.is_empty() {
        return Err("no title for the download".into());
    }

    if job.kind == "movie" {
        let main_vid = &videos[0].0;
        let main_sz = videos[0].1;
        let main_dir = main_vid.parent().unwrap_or(&base);
        let competing = videos[1..]
            .iter()
            .filter(|(p, sz)| !is_movie_extra(p, main_dir, *sz, main_sz))
            .count();
        if competing > 0 {
            return Err(format!(
                "{} movie videos found. Files kept for manual import in {}",
                competing + 1,
                incoming.display()
            ));
        }
        let vext = ext(&main_vid.to_string_lossy());
        let folder_name = if job.year > 0 {
            format!("{title} ({})", job.year)
        } else {
            title.clone()
        };
        let dest_dir = root.join("Movies").join(&folder_name);
        let dest_vid = dest_dir.join(format!("{folder_name}.{vext}"));
        moves.push((main_vid.clone(), dest_vid));

        let vstem = main_vid.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        for sub in &subs {
            let sname = sub.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let dest_sub_name = if !vstem.is_empty() && sname.starts_with(vstem) {
                sanitize_component(&format!("{folder_name}{}", &sname[vstem.len()..]))
            } else {
                sanitize_component(sname)
            };
            if !dest_sub_name.is_empty() {
                moves.push((sub.clone(), dest_dir.join(dest_sub_name)));
            }
        }
    } else {
        // TV show: place each episode, into the show's folder when it's already here.
        let show_name = existing_show(root, &title, job.year).unwrap_or_else(|| title.clone());
        let show_dir = root.join("TV Shows").join(&show_name);
        let one = videos.len() == 1;
        for (vid, _) in &videos {
            let vname = vid.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let vext = ext(vname);
            let (ps, pe, named) = ep_parts(vname);
            let (s, e) = if pe > 0 && (named || ps > 0) {
                (ps, pe)
            } else if one && job.season > 0 && job.episode > 0 {
                (job.season, job.episode)
            } else if pe > 0 && job.season > 0 {
                (job.season, pe)
            } else {
                (0, 0)
            };
            let (season_dir, base) = if e > 0 {
                (
                    show_dir.join(format!("Season {s:02}")),
                    format!("{show_name} - S{s:02}E{e:02}"),
                )
            } else {
                // No number to read: it keeps its own name, after the numbered ones.
                let s = job.season.max(1);
                let stem = vid.file_stem().and_then(|x| x.to_str()).unwrap_or("");
                let own = sanitize_component(&crate::library::names::clean(stem));
                if own.is_empty() {
                    return Err(format!("cannot name {vname}"));
                }
                (show_dir.join(format!("Season {s:02}")), own)
            };
            moves.push((vid.clone(), season_dir.join(format!("{base}.{vext}"))));

            let vstem = vid.file_stem().and_then(|x| x.to_str()).unwrap_or("");
            for sub in &subs {
                let sname = sub.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !vstem.is_empty() && sname.starts_with(vstem) {
                    let clean_sub = sanitize_component(&format!("{base}{}", &sname[vstem.len()..]));
                    if !clean_sub.is_empty() {
                        moves.push((sub.clone(), season_dir.join(clean_sub)));
                    }
                }
            }
        }
        job.title = show_name;
    }

    // Cleanup removes the entire incoming tree. Never silently discard a second source.
    let mut destinations = HashMap::new();
    for (src, dst) in &moves {
        if let Some(other) = destinations.insert(dst, src) {
            return Err(format!(
                "Import conflict: {} and {} both map to {}. Files kept for manual import.",
                other.display(),
                src.display(),
                dst.display()
            ));
        }
        if dst.exists() {
            return Err(format!("destination already exists: {}", dst.display()));
        }
    }

    // Perform moves with rollback on any error.
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (src, dst) in moves {
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                rollback(&done);
                return Err(e.to_string());
            }
        }
        if let Err(e) = move_file(&src, &dst) {
            rollback(&done);
            return Err(format!("moving {}: {e}", dst.display()));
        }
        done.push((src, dst));
    }

    let placed = done
        .iter()
        .filter_map(|(_, dst)| {
            dst.strip_prefix(root)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    Ok((placed, job))
}

/// The names worth reading for what a download is, best first: the biggest video's, the
/// folders it sits in, the archives', then the link's.
fn names_to_read(
    videos: &[(PathBuf, u64)],
    base: &Path,
    archives: &[PathBuf],
    url: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let name_of = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_string);
    if let Some((v, _)) = videos.first() {
        out.extend(name_of(v));
        let mut dir = v.parent();
        while let Some(d) = dir.filter(|d| d.starts_with(base) && *d != base) {
            out.extend(name_of(d));
            dir = d.parent();
        }
    }
    out.extend(archives.iter().filter_map(|a| name_of(a)));
    let u = url_name(url);
    if !u.is_empty() {
        out.push(u);
    }
    out
}

/// Decides what a link-only download is: a show when its main video, or two or more of its
/// videos, are marked as episodes (or a name marks a season); otherwise a film.
fn identify(job: &mut Job, videos: &[(PathBuf, u64)], names: &[String]) {
    let episodes = videos
        .iter()
        .filter(|(v, _)| {
            let n = v.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let r = guess_release(n);
            r.show && r.episode > 0
        })
        .count();
    let guesses: Vec<_> = names.iter().map(|n| guess_release(n)).collect();
    let main_is_episode = guesses.first().is_some_and(|g| g.show && g.episode > 0);
    let show = main_is_episode || episodes >= 2 || guesses.iter().any(|g| g.show && g.season > 0);
    job.kind = if show { "show" } else { "movie" }.into();
    // A name with a year or a season mark says more than a bare one (`video.mkv`).
    let telling =
        |g: &&crate::library::names::Release| !g.title.is_empty() && (g.year > 0 || g.show);
    if let Some(g) = guesses
        .iter()
        .find(telling)
        .or_else(|| guesses.iter().find(|g| !g.title.is_empty()))
    {
        job.title = g.title.clone();
        job.year = g.year;
    }
    if job.year == 0 {
        let t = norm_title(&job.title);
        if let Some(g) = guesses
            .iter()
            .find(|g| g.year > 0 && norm_title(&g.title) == t)
        {
            job.year = g.year;
        }
    }
    if show && job.season == 0 {
        job.season = guesses
            .iter()
            .map(|g| g.season)
            .find(|&s| s > 0)
            .unwrap_or(0);
    }
    if show && videos.len() == 1 && job.episode == 0 {
        if let Some(g) = guesses.iter().find(|g| g.episode > 0) {
            job.season = g.season;
            job.episode = g.episode;
        }
    }
}

/// A show folder already in the library with this title (and year, when both have one).
fn existing_show(root: &Path, title: &str, year: i32) -> Option<String> {
    let want = norm_title(title);
    let mut found = None;
    for e in std::fs::read_dir(root.join("TV Shows")).ok()?.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let (t, y) = split_title_year(&name);
        if norm_title(&t) != want {
            continue;
        }
        if year > 0 && y > 0 && y != year {
            continue;
        }
        found = Some(name);
        if year == 0 || y == year {
            break;
        }
    }
    found
}

/// The file name a link points at: a magnet's `dn`, or the URL's last path part, decoded.
pub fn url_name(url: &str) -> String {
    let url = url.trim();
    if let Some(q) = url.strip_prefix("magnet:?") {
        return q
            .split('&')
            .find_map(|kv| kv.strip_prefix("dn="))
            .map(|v| percent_decode(&v.replace('+', " ")))
            .unwrap_or_default();
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    let path = path.split_once("://").map_or(path, |(_, rest)| rest);
    match path.split_once('/') {
        Some((_, p)) => percent_decode(p.trim_end_matches('/').rsplit('/').next().unwrap_or("")),
        None => String::new(),
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && s.is_char_boundary(i + 3) {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Safely deletes an item (movie, show, season, or single episode) from the library.
pub fn delete_item(root: &Path, catalog: &Catalog, id: &str) -> Result<(), (u16, String)> {
    let Some(it) = catalog.get(id) else {
        return Err((404, "item not found".into()));
    };
    let canon_root = root.canonicalize().map_err(|e| (500, e.to_string()))?;

    // Deleting a season removes only its episodes + sidecars and prunes empty parent dirs,
    // so shows without separate `Season NN/` folders never lose their other seasons.
    if it.kind == Kind::Season {
        for &ei in &it.eps {
            let ep = catalog.item(ei);
            if let Some(f) = &ep.file {
                remove_file_and_prune(&canon_root, f, &ep.subs)?;
            }
        }
        return Ok(());
    }

    let target: PathBuf = match it.kind {
        Kind::Movie => {
            if !it.folder().is_empty() && it.folder() != "Movies" {
                root.join(it.folder())
            } else if let Some(f) = &it.file {
                f.clone()
            } else {
                return Err((404, "movie file not found".into()));
            }
        }
        Kind::Show => {
            if it.folder().is_empty() {
                return Err((404, "show folder not found".into()));
            }
            root.join(it.folder())
        }
        Kind::Season => unreachable!(),
        Kind::Episode => {
            let f = it
                .file
                .as_ref()
                .ok_or_else(|| (404, "episode file not found".to_string()))?;
            return remove_file_and_prune(&canon_root, f, &it.subs);
        }
    };

    let canon_target = target
        .canonicalize()
        .map_err(|_| (404, "target path missing".to_string()))?;
    // Never allow deleting root itself, Movies/, TV Shows/, or anything outside root.
    if !canon_target.starts_with(&canon_root)
        || canon_target == canon_root
        || canon_target == canon_root.join("Movies")
        || canon_target == canon_root.join("TV Shows")
    {
        return Err((403, "refused to delete protected path".into()));
    }

    if canon_target.is_dir() {
        std::fs::remove_dir_all(&canon_target).map_err(|e| (500, e.to_string()))?;
    } else {
        remove_file_and_prune(&canon_root, &canon_target, &it.subs)?;
    }
    Ok(())
}

/// Deletes one video file inside the library, its subtitles, and folders left empty.
pub fn remove_local_file(
    root: &Path,
    file: &Path,
    subs: &[crate::library::catalog::Sub],
) -> Result<(), (u16, String)> {
    let canon_root = root.canonicalize().map_err(|e| (500, e.to_string()))?;
    remove_file_and_prune(&canon_root, file, subs)
}

fn remove_file_and_prune(
    canon_root: &Path,
    file: &Path,
    subs: &[crate::library::catalog::Sub],
) -> Result<(), (u16, String)> {
    let canon_file = file
        .canonicalize()
        .map_err(|_| (404, "target path missing".to_string()))?;
    if !canon_file.starts_with(canon_root)
        || canon_file == canon_root
        || canon_file == canon_root.join("Movies")
        || canon_file == canon_root.join("TV Shows")
    {
        return Err((403, "refused to delete protected path".into()));
    }
    std::fs::remove_file(&canon_file).map_err(|e| (500, e.to_string()))?;
    for sub in subs {
        if let Ok(cs) = sub.file.canonicalize() {
            if cs.starts_with(canon_root) {
                let _ = std::fs::remove_file(cs);
            }
        }
    }
    let mut cur = canon_file.parent().map(Path::to_path_buf);
    while let Some(dir) = cur {
        if dir == canon_root
            || dir == canon_root.join("Movies")
            || dir == canon_root.join("TV Shows")
        {
            break;
        }
        if std::fs::remove_dir(&dir).is_err() {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Cross-device fallback: copy to temp beside dst, rename, remove src.
            let tmp = dst.with_extension("mc.tmp");
            if let Err(e) = std::fs::copy(src, &tmp) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            std::fs::rename(&tmp, dst)?;
            let _ = std::fs::remove_file(src);
            Ok(())
        }
    }
}

fn rollback(done: &[(PathBuf, PathBuf)]) {
    for (src, dst) in done.iter().rev() {
        let _ = move_file(dst, src);
        if let Some(parent) = dst.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            out.extend(walk_files(&p));
        } else if e.file_type().is_ok_and(|t| t.is_file()) {
            out.push(p);
        }
    }
    out.sort();
    out
}

fn sanitize_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches('.')
        .trim()
        .to_string()
}

fn validate_7z_slt_listing(listing: &str) -> Result<(), String> {
    let mut in_entries = false;
    for line in listing.lines() {
        if !in_entries {
            if line.trim() == "----------" {
                in_entries = true;
            }
            continue;
        }
        if let Some(p) = line.strip_prefix("Path = ") {
            if p.starts_with('/')
                || p.starts_with('\\')
                || p.split(['/', '\\']).any(|seg| seg == "..")
            {
                return Err(format!("unsafe archive path: {p}"));
            }
        } else if let Some(attr) = line.strip_prefix("Attributes = ") {
            if attr.contains('l') || attr.contains('L') {
                return Err("archive contains symbolic links (refused)".into());
            }
        }
    }
    Ok(())
}

fn is_movie_extra(path: &Path, main_dir: &Path, sz: u64, main_sz: u64) -> bool {
    // Trailers, featurettes, and small bonus clips should not block a movie import,
    // while multi-part films (comparable sizes) still pause for manual review.
    if sz.saturating_mul(4) < main_sz {
        return true;
    }
    // Check only path segments below the main video's folder (never the shared release folder),
    // and match whole tokens so titles like "Extraction" or "The Interview" never false-match.
    let rel = path
        .strip_prefix(main_dir)
        .unwrap_or_else(|_| path.file_name().map(Path::new).unwrap_or(path));
    rel.components().any(|c| {
        let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        s.split(|ch: char| !ch.is_ascii_alphanumeric()).any(|tok| {
            matches!(
                tok,
                "extra"
                    | "extras"
                    | "featurette"
                    | "featurettes"
                    | "trailer"
                    | "trailers"
                    | "bonus"
                    | "deleted"
                    | "interview"
                    | "interviews"
            )
        })
    })
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod throttle_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn poll_throttles_progress_saves_but_persists_transitions_immediately() {
        let dir = std::env::temp_dir().join(format!("ingest-throttle-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let state = dir.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let status = Arc::new(Mutex::new("active".to_string()));
        let done_bytes = Arc::new(AtomicU64::new(100));
        let stop = Arc::new(AtomicBool::new(false));
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let st_bg = status.clone();
        let db_bg = done_bytes.clone();
        let stop_bg = stop.clone();
        let srv = std::thread::spawn(move || {
            ln.set_nonblocking(true).unwrap();
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = ln.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut clen = 0usize;
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                    if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_in = vec![0u8; clen];
                let _ = std::io::Read::read_exact(&mut r, &mut body_in);
                let text = String::from_utf8_lossy(&body_in);
                let resp = if text.contains("aria2.addUri") {
                    let gid = text
                        .split("\"gid\":\"")
                        .nth(1)
                        .and_then(|x| x.split('"').next())
                        .unwrap_or("1111111111111111");
                    format!(r#"{{"jsonrpc":"2.0","id":"1","result":"{gid}"}}"#)
                } else {
                    let cur_st = st_bg.lock().unwrap().clone();
                    let db = db_bg.load(Ordering::Relaxed);
                    format!(
                        r#"{{"jsonrpc":"2.0","id":"1","result":{{"status":"{cur_st}","totalLength":"1000","completedLength":"{db}","downloadSpeed":"500"}}}}"#
                    )
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
            }
        });

        let aria = Aria2::new(format!("http://{addr}/jsonrpc"), String::new());
        let events = Arc::new(Events::load(Some(&state)));
        let filing = Filing::new(root, Some(&state), Some(aria), events);
        filing
            .add_job(NewJob {
                url: "http://10.0.0.5/Sample.2024.mkv".into(),
                kind: "movie".into(),
                title: "Sample".into(),
                year: 2024,
                season: 0,
                episode: 0,
                source: String::new(),
            })
            .unwrap();

        let jobs_file = state.join("jobs.json");
        // First poll transitions queued -> downloading: MUST save immediately!
        filing.poll_once();
        let disk = std::fs::read_to_string(&jobs_file).unwrap();
        assert!(disk.contains("\"state\":\"downloading\""), "{disk}");
        assert!(disk.contains("\"done_bytes\":100"), "{disk}");

        // Second poll only changes bytes (100 -> 250): must NOT rewrite jobs.json within 30s!
        done_bytes.store(250, Ordering::Relaxed);
        filing.poll_once();
        assert_eq!(filing.list()[0].done_bytes, 250);
        let disk2 = std::fs::read_to_string(&jobs_file).unwrap();
        assert!(
            disk2.contains("\"done_bytes\":100"),
            "progress-only poll should be throttled: {disk2}"
        );

        // Once 30s has elapsed, a progress-only poll DOES persist!
        filing.lock().last_saved =
            Some(Instant::now() - PROGRESS_SAVE_EVERY - Duration::from_secs(1));
        done_bytes.store(400, Ordering::Relaxed);
        filing.poll_once();
        let disk3 = std::fs::read_to_string(&jobs_file).unwrap();
        assert!(disk3.contains("\"done_bytes\":400"), "{disk3}");

        // State transition downloading -> paused persists immediately even right after a save!
        *status.lock().unwrap() = "paused".into();
        filing.poll_once();
        let disk4 = std::fs::read_to_string(&jobs_file).unwrap();
        assert!(disk4.contains("\"state\":\"paused\""), "{disk4}");

        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
