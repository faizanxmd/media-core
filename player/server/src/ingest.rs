//! Clean download ingest: `aria2c` download → optional `7z` unpack → atomic library
//! placement with full rollback. Zero `ffmpeg`, zero Light copies, zero file rewrites:
//! once a file lands, it plays immediately over `core://`.

use crate::aria2::Aria2;
use crate::auth::rand_hex;
use crate::catalog::{ext, write_atomic_private, Catalog, Kind, VIDEO_EXT};
use crate::json::{self, Value};
use crate::names::ep_parts;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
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
}

impl Ingest {
    pub fn new(root: PathBuf, state: Option<&Path>, aria: Option<Aria2>) -> Ingest {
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
        let kind = match req.kind.as_str() {
            "movie" | "show" => req.kind.clone(),
            _ => return Err((400, "kind must be movie or show".into())),
        };
        let title = sanitize_component(&req.title);
        if title.is_empty() {
            return Err((400, "title is required".into()));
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
            year: req.year,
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
                        job.state = "failed".into();
                        job.error = if st.error_message.is_empty() {
                            "download failed".into()
                        } else {
                            st.error_message.clone()
                        };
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
                let result = place_downloaded(&self.root, &incoming, &job);
                let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(j) = g.iter_mut().find(|j| j.id == job.id) {
                    j.updated = unix_now();
                    match result {
                        Ok(placed) => {
                            j.state = "done".into();
                            j.placed = placed;
                            let _ = std::fs::remove_dir_all(&incoming);
                            let _ = aria.remove(&j.gid);
                            placed_any = true;
                        }
                        Err(e) => {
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
    let mut files = walk_files(incoming);
    let archives: Vec<PathBuf> = files
        .iter()
        .filter(|p| ARCHIVE_EXT.contains(&ext(&p.to_string_lossy()).as_str()))
        .cloned()
        .collect();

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

    let subs: Vec<PathBuf> = files
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            SUB_EXT.contains(&ext(name).as_str())
        })
        .cloned()
        .collect();

    let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
    let title = sanitize_component(&job.title);

    if job.kind == "movie" {
        // Largest video wins.
        videos.sort_by_key(|(_, sz)| std::cmp::Reverse(*sz));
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
        // TV show: place each episode.
        let show_dir = root.join("TV Shows").join(&title);
        for (vid, _) in &videos {
            let vname = vid.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let (ps, pe, ok) = ep_parts(vname);
            let (s, e) = if ok {
                (ps, pe)
            } else if job.season > 0 && job.episode > 0 {
                (job.season, job.episode)
            } else {
                return Err(format!("cannot determine season/episode for {vname}"));
            };
            let vext = ext(vname);
            let season_dir = show_dir.join(format!("Season {s:02}"));
            let base = format!("{title} - S{s:02}E{e:02}");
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
    }

    // Deduplicate destination paths (e.g. duplicate subtitle names across archive subfolders).
    let mut seen_dst: HashSet<PathBuf> = HashSet::new();
    moves.retain(|(_, dst)| seen_dst.insert(dst.clone()));

    // Refuse to overwrite anything already in the library.
    for (_, dst) in &moves {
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
    Ok(placed)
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
    use super::validate_7z_slt_listing;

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
