//! Clean download ingest: `aria2c` download → optional `7z` unpack → atomic library
//! placement with full rollback. Zero `ffmpeg`, zero Light copies, zero file rewrites:
//! once a file lands, it plays immediately over `core://`.

use crate::aria2::Aria2;
use crate::auth::rand_hex;
use crate::catalog::{ext, write_atomic_private, Catalog, Kind, VIDEO_EXT};
use crate::events::Events;
use crate::json::{self, Value};
use crate::names::{ep_parts, guess_release, norm_title, split_title_year};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const ARCHIVE_EXT: &[&str] = &["zip", "rar", "7z"];
const SUB_EXT: &[&str] = &["srt", "vtt", "ass", "ssa"];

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
        })
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "queued" | "downloading" | "paused" | "unpacking" | "placing"
        )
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
}

pub struct Ingest {
    root: PathBuf,
    jobs_path: Option<PathBuf>,
    aria: Option<Aria2>,
    jobs: Mutex<Vec<Job>>,
    events: Arc<Events>,
}

impl Ingest {
    pub fn new(
        root: PathBuf,
        state: Option<&Path>,
        aria: Option<Aria2>,
        events: Arc<Events>,
    ) -> Ingest {
        let jobs_path = state.map(|s| s.join("jobs.json"));
        let mut loaded: Vec<Job> = jobs_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| json::parse(&s).ok())
            .map(|v| {
                v.get("jobs")
                    .map(Value::arr)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Job::from_json)
                    .collect()
            })
            .unwrap_or_default();
        // Recover any job interrupted mid-unpack/place across a server restart.
        for j in &mut loaded {
            if matches!(j.state.as_str(), "placing" | "unpacking") {
                if root.join(".incoming").join(&j.id).is_dir() && !j.gid.is_empty() {
                    j.state = "downloading".into();
                } else {
                    j.state = "failed".into();
                    j.error = "interrupted during placement".into();
                }
            }
        }
        Ingest {
            root,
            jobs_path,
            aria,
            jobs: Mutex::new(loaded),
            events,
        }
    }

    pub fn has_aria2(&self) -> bool {
        self.aria.is_some()
    }

    pub fn aria2_ok(&self) -> bool {
        self.aria.as_ref().is_some_and(|a| a.version().is_ok())
    }

    pub fn list(&self) -> Vec<Job> {
        self.jobs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn active_count(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|j| j.is_active())
            .count()
    }

    /// Queues a download via `aria2c` into `<library>/.incoming/<job_id>/`.
    pub fn add_job(&self, req: NewJob) -> Result<Job, (u16, String)> {
        let Some(aria) = &self.aria else {
            return Err((503, "aria2c is not configured".into()));
        };
        if req.url.trim().is_empty() {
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

        let id = format!("j_{}", rand_hex(6));
        let incoming = self.incoming_dir(&id);
        std::fs::create_dir_all(&incoming).map_err(|e| (500, e.to_string()))?;

        let gid = aria
            .add_uri(req.url.trim(), &incoming, None)
            .map_err(|e| (502, format!("aria2: {e}")))?;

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
            state: "downloading".into(),
            total_bytes: 0,
            done_bytes: 0,
            speed_bps: 0,
            error: String::new(),
            placed: Vec::new(),
            created: now,
            updated: now,
        };
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        g.push(job.clone());
        self.save_locked(&g);
        Ok(job)
    }

    /// Runs an action (`pause`, `resume`, `cancel`) on a job.
    pub fn action(&self, id: &str, act: &str) -> Result<Job, (u16, String)> {
        let Some(aria) = &self.aria else {
            return Err((503, "aria2c is not configured".into()));
        };
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let Some(job) = g.iter_mut().find(|j| j.id == id) else {
            return Err((404, "job not found".into()));
        };
        match act {
            "pause" => {
                if !job.gid.is_empty() {
                    aria.pause(&job.gid).map_err(|e| (502, e))?;
                }
                job.state = "paused".into();
            }
            "resume" => {
                if !job.gid.is_empty() {
                    aria.unpause(&job.gid).map_err(|e| (502, e))?;
                }
                job.state = "downloading".into();
            }
            "cancel" => {
                if !job.gid.is_empty() {
                    let _ = aria.remove(&job.gid);
                }
                let _ = std::fs::remove_dir_all(self.incoming_dir(&job.id));
                job.state = "cancelled".into();
            }
            _ => return Err((400, "unknown action (use pause, resume or cancel)".into())),
        }
        job.updated = unix_now();
        let out = job.clone();
        self.save_locked(&g);
        Ok(out)
    }

    /// Removes finished (`done`, `failed`, `cancelled`) jobs from the list.
    pub fn clear_finished(&self) -> usize {
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let before = g.len();
        g.retain(|j| !j.is_finished());
        let removed = before - g.len();
        if removed > 0 {
            self.save_locked(&g);
        }
        removed
    }

    /// Polls `aria2` for active jobs and places any completed downloads into the library.
    /// Returns `true` if at least one job finished placing new files (caller should refresh catalog).
    pub fn poll_once(&self) -> bool {
        let Some(aria) = &self.aria else {
            return false;
        };
        let snapshot: Vec<(String, String)> = {
            let g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
            g.iter()
                .filter(|j| matches!(j.state.as_str(), "queued" | "downloading" | "paused"))
                .filter(|j| !j.gid.is_empty())
                .map(|j| (j.id.clone(), j.gid.clone()))
                .collect()
        };
        let mut placed_any = false;
        for (id, gid) in snapshot {
            let Ok(st) = aria.tell_status(&gid) else {
                continue;
            };
            let mut ready_to_place = None;
            {
                let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
                let Some(job) = g.iter_mut().find(|j| j.id == id) else {
                    continue;
                };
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
                self.save_locked(&g);
            }

            if let Some(job) = ready_to_place {
                let incoming = self.incoming_dir(&job.id);
                let result = place_downloaded_as(&self.root, &incoming, &job);
                let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(j) = g.iter_mut().find(|j| j.id == job.id) {
                    j.updated = unix_now();
                    match result {
                        Ok((placed, as_job)) => {
                            j.state = "done".into();
                            j.placed = placed;
                            j.kind = as_job.kind;
                            j.title = as_job.title;
                            j.year = as_job.year;
                            let _ = std::fs::remove_dir_all(&incoming);
                            let _ = aria.remove(&j.gid);
                            placed_any = true;
                        }
                        Err(e) => {
                            self.events.add("download", format!("{}: {e}", j.title));
                            j.state = "failed".into();
                            j.error = e;
                        }
                    }
                    self.save_locked(&g);
                }
            }
        }
        placed_any
    }

    fn incoming_dir(&self, id: &str) -> PathBuf {
        self.root.join(".incoming").join(id)
    }

    fn save_locked(&self, jobs: &[Job]) {
        let Some(path) = &self.jobs_path else {
            return;
        };
        let mut root = Value::obj();
        root.push("jobs", Value::Arr(jobs.iter().map(Job::to_json).collect()));
        let _ = write_atomic_private(path, root.to_json().as_bytes());
    }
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
        if videos.len() > 1 {
            return Err(format!(
                "{} movie videos found. Files kept for manual import in {}",
                videos.len(),
                incoming.display()
            ));
        }
        let main_vid = &videos[0].0;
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
                let own = sanitize_component(&crate::names::clean(stem));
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
    let telling = |g: &&crate::names::Release| !g.title.is_empty() && (g.year > 0 || g.show);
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

fn remove_file_and_prune(
    canon_root: &Path,
    file: &Path,
    subs: &[crate::catalog::Sub],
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

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "core-engine-ingest-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn put(&self, rel: &str, bytes: usize) {
            let f = self.0.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, vec![0u8; bytes]).unwrap();
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn auto_job(url: &str) -> Job {
        Job {
            id: "j_test".into(),
            url: url.into(),
            kind: "auto".into(),
            title: "Download".into(),
            year: 0,
            season: 0,
            episode: 0,
            gid: String::new(),
            state: "placing".into(),
            total_bytes: 0,
            done_bytes: 0,
            speed_bps: 0,
            error: String::new(),
            placed: Vec::new(),
            created: 0,
            updated: 0,
        }
    }

    #[test]
    fn conflicting_episodes_preserve_every_source() {
        let t = Tmp::new("conflict");
        let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
        let names = [
            "Forest.S01E01.A.mkv",
            "Forest.S01E01.B.mkv",
            "Forest.S01E02.mkv",
        ];
        for name in names {
            t.put(&format!("inc/{name}"), 32);
        }
        let err = place_downloaded_as(&root, &inc, &auto_job("https://example.com/x")).unwrap_err();
        assert!(err.contains(names[0]) && err.contains(names[1]), "{err}");
        assert!(!root.exists());
        for name in names {
            assert!(inc.join(name).is_file());
        }
    }

    #[test]
    fn multiple_movie_videos_need_review_before_cleanup() {
        let t = Tmp::new("parts");
        t.put("inc/Forest.Part1.mkv", 100);
        t.put("inc/Forest.Part2.mkv", 90);
        let mut job = auto_job("https://example.com/x");
        job.kind = "movie".into();
        assert!(place_downloaded(&t.0.join("lib"), &t.0.join("inc"), &job).is_err());
        assert_eq!(walk_files(&t.0.join("inc")).len(), 2);
    }

    #[test]
    fn link_names() {
        assert_eq!(
            url_name("https://cdn.example.com/files/Arrival.2016.1080p.mkv?token=abc"),
            "Arrival.2016.1080p.mkv"
        );
        assert_eq!(
            url_name("https://example.com/dl/The%20Bear%20S03.zip"),
            "The Bear S03.zip"
        );
        assert_eq!(
            url_name("magnet:?xt=urn:btih:abc&dn=Dark.S02.1080p&tr=udp"),
            "Dark.S02.1080p"
        );
        assert_eq!(url_name("https://example.com"), "");
        assert_eq!(url_name("https://example.com/a%2"), "a%2");
    }

    #[test]
    fn a_link_only_film_is_read_from_its_file() {
        let t = Tmp::new("film");
        let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
        t.put(
            "inc/Some.Folder/Dune.Part.Two.2024.2160p.WEB-DL.DV.mkv",
            3000,
        );
        t.put(
            "inc/Some.Folder/Dune.Part.Two.2024.2160p.WEB-DL.DV.en.srt",
            10,
        );
        t.put("inc/Some.Folder/sample.mkv", 100);
        let (placed, job) =
            place_downloaded_as(&root, &inc, &auto_job("https://example.com/x")).unwrap();
        assert_eq!(job.kind, "movie");
        assert_eq!((job.title.as_str(), job.year), ("Dune Part Two", 2024));
        assert!(placed.contains(&"Movies/Dune Part Two (2024)/Dune Part Two (2024).mkv".into()));
        assert!(root
            .join("Movies/Dune Part Two (2024)/Dune Part Two (2024).en.srt")
            .is_file());
    }

    #[test]
    fn a_link_only_season_pack_joins_the_show_already_there() {
        let t = Tmp::new("pack");
        let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
        t.put(
            "lib/TV Shows/Severance (2022)/Season 01/Severance - S01E01.mkv",
            10,
        );
        t.put(
            "inc/Severance.S02.1080p.WEB/Severance.S02E01.1080p.WEB.mkv",
            2000,
        );
        t.put(
            "inc/Severance.S02.1080p.WEB/Severance.S02E02.1080p.WEB.mkv",
            2100,
        );
        t.put("inc/Severance.S02.1080p.WEB/Extras Featurette.mkv", 500);
        let (placed, job) = place_downloaded_as(
            &root,
            &inc,
            &auto_job("magnet:?xt=urn:btih:x&dn=Severance.S02.1080p.WEB"),
        )
        .unwrap();
        assert_eq!(
            (job.kind.as_str(), job.title.as_str()),
            ("show", "Severance (2022)")
        );
        let show = root.join("TV Shows/Severance (2022)/Season 02");
        assert!(show.join("Severance (2022) - S02E01.mkv").is_file());
        assert!(show.join("Severance (2022) - S02E02.mkv").is_file());
        assert!(show.join("Extras Featurette.mkv").is_file());
        assert_eq!(placed.len(), 3);
    }

    #[test]
    fn a_link_only_episode_with_a_bare_name_uses_the_link() {
        let t = Tmp::new("ep");
        let (root, inc) = (t.0.join("lib"), t.0.join("inc"));
        t.put("inc/video.mkv", 2000);
        let (_, job) = place_downloaded_as(
            &root,
            &inc,
            &auto_job("https://example.com/Fargo.S03E04.720p.mkv"),
        )
        .unwrap();
        assert_eq!((job.kind.as_str(), job.title.as_str()), ("show", "Fargo"));
        // The file's own name has no number: season and episode came from the link.
        assert!(root
            .join("TV Shows/Fargo/Season 03/Fargo - S03E04.mkv")
            .is_file());
    }

    #[test]
    fn ignores_archive_header_path_and_allows_safe_entries() {
        let listing = "\
Listing archive: /srv/media/.incoming/j_123/show.zip

--
Path = /srv/media/.incoming/j_123/show.zip
Type = zip

----------
Path = Show.S01/Show.S01E01.mkv
Folder = -
Attributes = 
";
        assert!(validate_7z_slt_listing(listing).is_ok());
    }

    #[test]
    fn rejects_traversal_absolute_and_symlink_entries() {
        let traversal = "----------\nPath = ../evil.mkv\n";
        assert!(validate_7z_slt_listing(traversal).is_err());

        let absolute = "----------\nPath = /etc/passwd\n";
        assert!(validate_7z_slt_listing(absolute).is_err());

        let symlink = "----------\nPath = link.mkv\nAttributes = L\n";
        assert!(validate_7z_slt_listing(symlink).is_err());
    }
}
