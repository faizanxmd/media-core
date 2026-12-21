//! Idle background workers: v2 scrub thumbnail generation, diagnostics, and cloud head/resume warming.

use super::App;
use crate::json::JsonExt;
use crate::library::Library;
use coreplayer::io::{ByteSource, CachedFile, FileSource, ReadTier, Source};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub(super) struct ThumbJobDiag {
    source: &'static str,
    state: &'static str,
    done: usize,
    total: usize,
    frames: usize,
    yields: u32,
    last_progress_unix: Option<i64>,
    last_yield_unix: Option<i64>,
    last_error: Option<String>,
    retry_at_unix: Option<i64>,
    updated_unix: i64,
}

/// A v2 scrub thumbnail response: either a completed strip file or a partial strip built
/// on the fly from a resumable checkpoint.
pub enum ThumbPayload {
    Complete(PathBuf),
    Partial(Vec<u8>),
}

impl App {
    pub(crate) fn legacy_strip(&self, id: &str) -> Option<PathBuf> {
        let path = self.thumbs.file_of(id)?;
        let r = self.library.resolve_v1_id(id).ok()??;
        let file = r.file?;
        (file.identity_key.starts_with("local:") && r.locations.iter().any(|l| l.available))
            .then_some(path)
    }

    pub(crate) fn legacy_thumb_count(&self, id: &str) -> usize {
        let n = self.thumbs.count(id);
        if n > 0 && self.legacy_strip(id).is_some() {
            n
        } else {
            0
        }
    }

    /// The v2 scrub strip for a v1 id, when one has been made.
    pub fn thumb_strip_v2(&self, v1_id: &str) -> Option<PathBuf> {
        let v2 = self.v2_dir()?;
        let file = self.library.resolve_v1_id(v1_id).ok()??.file?;
        let p = crate::thumbs_v2::strip_path(&v2, &file.id);
        if p.is_file() {
            return Some(p);
        }
        if file.thumb_count > 0 {
            let _ = self.library.set_thumb_count(&file.id, 0);
        }
        None
    }

    /// The v2 scrub strip for a v1 id, falling back to a partial strip assembled from an
    /// in-progress `MCK2` checkpoint when no complete strip exists yet.
    pub fn thumb_strip_v2_or_partial(&self, v1_id: &str) -> Option<ThumbPayload> {
        if let Some(p) = self.thumb_strip_v2(v1_id) {
            return Some(ThumbPayload::Complete(p));
        }
        let v2 = self.v2_dir()?;
        let file = self.library.resolve_v1_id(v1_id).ok()??.file?;
        let part = crate::thumbs_v2::part_path(&v2, &file.id);
        crate::thumbs_v2::partial_strip(&part, &file.id).map(|(bin, _)| ThumbPayload::Partial(bin))
    }

    /// Number of decoded frames available in an in-progress checkpoint for `v1_id` (0 if none).
    pub fn partial_thumb_count_v1(&self, v1_id: &str) -> usize {
        let Some(v2) = self.v2_dir() else {
            return 0;
        };
        let Some(file) = self
            .library
            .resolve_v1_id(v1_id)
            .ok()
            .flatten()
            .and_then(|r| r.file)
        else {
            return 0;
        };
        let part = crate::thumbs_v2::part_path(&v2, &file.id);
        crate::thumbs_v2::checkpoint_info(&part, Some(&file.id)).map_or(0, |(_, info)| info.frames)
    }

    /// Diagnostic summary of background thumbnail generation jobs (in-memory state plus any
    /// `.part` checkpoints on disk so paused/interrupted jobs stay visible across restarts).
    pub fn thumb_diagnostics(&self) -> crate::json::Value {
        use crate::json::Value;
        let now_unix = crate::unix_now();
        let mut by_id: HashMap<String, Value> = HashMap::new();
        let mut checkpoints: HashMap<String, crate::thumbs_v2::CheckpointInfo> = HashMap::new();
        if let Some(v2) = self.v2_dir() {
            if let Ok(entries) = std::fs::read_dir(v2.join("thumbs")) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("part") {
                        if let Some((fid, info)) = crate::thumbs_v2::checkpoint_info(&p, None) {
                            checkpoints.insert(fid, info);
                        }
                    }
                }
            }
        }
        let skips: HashMap<String, i64> = {
            let now = Instant::now();
            self.skipped_thumbs()
                .iter()
                .filter_map(|(k, until)| {
                    until
                        .checked_duration_since(now)
                        .map(|left| (k.clone(), now_unix + left.as_secs() as i64))
                })
                .collect()
        };
        let mem: Vec<(String, ThumbJobDiag)> = self
            .thumbs_v2_diag
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (fid, d) in mem {
            let cp = checkpoints.remove(&fid);
            let mut o = Value::obj();
            o.push("file_id", fid.as_str());
            o.push("source", d.source);
            o.push("state", d.state);
            let done = cp.as_ref().map_or(d.done, |c| c.done.max(d.done));
            let total = cp.as_ref().map_or(d.total, |c| c.total.max(d.total));
            let frames = cp.as_ref().map_or(d.frames, |c| c.frames.max(d.frames));
            o.push("done", done as i64);
            o.push("total", total as i64);
            o.push("frames", frames as i64);
            o.push(
                "partial_available",
                cp.as_ref().is_some_and(|c| c.frames > 0),
            );
            if let Some(ms) = cp.as_ref().and_then(|c| c.last_pts_ms) {
                o.push("last_pts_ms", ms);
            }
            if d.yields > 0 {
                o.push("yields", d.yields as i64);
            }
            if let Some(ts) = cp
                .as_ref()
                .and_then(|c| c.modified_unix)
                .or(d.last_progress_unix)
            {
                o.push("last_progress_at", ts);
            }
            if let Some(ts) = d.last_yield_unix {
                o.push("last_yield_at", ts);
            }
            if let Some(err) = &d.last_error {
                o.push("last_error", err.as_str());
            }
            if let Some(ts) = skips.get(&fid).copied().or(d.retry_at_unix) {
                if ts > now_unix {
                    o.push("retry_at", ts);
                }
            }
            o.push("updated_at", d.updated_unix);
            by_id.insert(fid, o);
        }
        // Any checkpoint on disk not yet in memory (e.g. after a restart).
        for (fid, cp) in checkpoints {
            let mut o = Value::obj();
            o.push("file_id", fid.as_str());
            o.push("source", "unknown");
            o.push("state", "checkpointed");
            o.push("done", cp.done as i64);
            o.push("total", cp.total as i64);
            o.push("frames", cp.frames as i64);
            o.push("partial_available", cp.frames > 0);
            if let Some(ms) = cp.last_pts_ms {
                o.push("last_pts_ms", ms);
            }
            if let Some(ts) = cp.modified_unix {
                o.push("last_progress_at", ts);
                o.push("updated_at", ts);
            }
            if let Some(&ts) = skips.get(&fid) {
                if ts > now_unix {
                    o.push("retry_at", ts);
                }
            }
            by_id.insert(fid, o);
        }
        let mut jobs: Vec<Value> = by_id.into_values().collect();
        jobs.sort_by(|a, b| b.n("updated_at").total_cmp(&a.n("updated_at")));
        jobs.truncate(32);
        let mut out = Value::obj();
        out.push("jobs", jobs);
        let c = self.thumb_capture.stats();
        let mut cap = Value::obj();
        cap.push("queued", c.queued as i64);
        cap.push("dropped", c.dropped as i64);
        cap.push("saved", c.saved as i64);
        cap.push("undecoded", c.undecoded as i64);
        cap.push("finished", c.finished as i64);
        cap.push("skipped", c.skipped as i64);
        out.push("playback_capture", cap);
        out
    }

    fn note_thumb_job(
        &self,
        file_id: &str,
        source: &'static str,
        f: impl FnOnce(&mut ThumbJobDiag),
    ) {
        let now = crate::unix_now();
        let mut map = self
            .thumbs_v2_diag
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if map.len() >= 64 && !map.contains_key(file_id) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.updated_unix)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        let entry = map.entry(file_id.to_string()).or_insert(ThumbJobDiag {
            source,
            state: "running",
            done: 0,
            total: 0,
            frames: 0,
            yields: 0,
            last_progress_unix: None,
            last_yield_unix: None,
            last_error: None,
            retry_at_unix: None,
            updated_unix: now,
        });
        entry.source = source;
        entry.updated_unix = now;
        f(entry);
    }

    /// Makes missing v2 scrub strips (`<state>/v2/thumbs/<file id>.bin`), one file at a
    /// time, stopping the moment `busy()` says something plays. Library files are read from
    /// disk; cloud files only through the cache, and only when their container has a keyframe
    /// index (never a whole film over the internet to find keyframes). A library file that
    /// already has a v1 strip is served from that one. Returns the strips made.
    pub fn generate_thumbs_v2(&self, busy: &dyn Fn() -> bool) -> usize {
        let Some(v2) = self.v2_dir() else {
            return 0;
        };
        let _g = self
            .thumbs_v2_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.skipped_thumbs()
            .retain(|_, until| *until > Instant::now());
        let skip_len = self.skipped_thumbs().len();
        let jobs = match self.library.files_needing_thumbs(skip_len + 32) {
            Ok(j) => j,
            Err(_) => return 0,
        };
        let mut made = 0;
        for job in jobs {
            if busy() {
                break;
            }
            if self.skipped_thumbs().contains_key(&job.file_id) {
                continue;
            }
            let path = crate::thumbs_v2::strip_path(&v2, &job.file_id);
            if let Some(h) = crate::thumbs_v2::read_mct2_header(&path) {
                let _ = self.library.set_thumb_count(&job.file_id, h.frames as i64);
                continue;
            }
            if job.local_path.is_some()
                && job.v1_ids.iter().any(|id| self.legacy_thumb_count(id) > 0)
            {
                self.skip_thumbs(&job.file_id);
                continue;
            }
            let source_kind = if job.local_path.is_some() {
                "local"
            } else {
                "cloud"
            };
            let part = crate::thumbs_v2::part_path(&v2, &job.file_id);
            let pre_cp =
                crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id)).map(|(_, i)| i);
            self.note_thumb_job(&job.file_id, source_kind, |d| {
                d.state = "running";
                d.retry_at_unix = None;
                if let Some(cp) = &pre_cp {
                    d.done = cp.done;
                    d.total = cp.total;
                    d.frames = cp.frames;
                    d.last_progress_unix = cp.modified_unix;
                }
            });
            // The cached file stays open while its strip is made.
            let mut _held = None;
            let mut opts = crate::thumbs_v2::Options::default();
            let src: Source = if let Some(p) = &job.local_path {
                match FileSource::open(p) {
                    Ok(f) => Arc::new(f),
                    Err(e) => {
                        let reason = safe_thumb_reason(&format!("open failed: {}", e.kind()));
                        let retry_at = self.skip_thumbs(&job.file_id);
                        self.note_thumb_job(&job.file_id, source_kind, |d| {
                            d.state = "failed";
                            d.last_error = Some(reason);
                            d.retry_at_unix = Some(retry_at);
                        });
                        continue;
                    }
                }
            } else {
                opts.require_index = true;
                match self.cloud_thumb_source(job.torbox) {
                    Ok((src, cf)) => {
                        _held = Some(cf);
                        src
                    }
                    Err((reason, transient)) => {
                        let retry_at = if transient {
                            self.skip_thumbs_for(&job.file_id, 120)
                        } else {
                            self.skip_thumbs(&job.file_id)
                        };
                        self.note_thumb_job(&job.file_id, source_kind, |d| {
                            d.state = "failed";
                            d.last_error = Some(safe_thumb_reason(&reason));
                            d.retry_at_unix = Some(retry_at);
                        });
                        continue;
                    }
                }
            };
            match crate::thumbs_v2::generate(src, &job.file_id, &v2, &opts, busy) {
                crate::thumbs_v2::GenOutcome::Done { frames } => {
                    let _ = self.library.set_thumb_count(&job.file_id, frames as i64);
                    let now = crate::unix_now();
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "done";
                        d.done = frames;
                        d.total = frames;
                        d.frames = frames;
                        d.last_progress_unix = Some(now);
                        d.last_error = None;
                        d.retry_at_unix = None;
                    });
                    made += 1;
                }
                crate::thumbs_v2::GenOutcome::Yielded { done, total } => {
                    let cp = crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id))
                        .map(|(_, i)| i);
                    let now = crate::unix_now();
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "yielded";
                        d.done = cp.as_ref().map_or(done, |c| c.done);
                        d.total = cp.as_ref().map_or(total, |c| c.total);
                        d.frames = cp.as_ref().map_or(done, |c| c.frames);
                        d.yields += 1;
                        d.last_yield_unix = Some(now);
                        if let Some(ts) = cp.and_then(|c| c.modified_unix) {
                            d.last_progress_unix = Some(ts);
                        }
                    });
                    break;
                }
                crate::thumbs_v2::GenOutcome::TransientFailed(reason) => {
                    let safe = safe_thumb_reason(&reason);
                    let retry_at = self.skip_thumbs_for(&job.file_id, 120);
                    let cp = crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id))
                        .map(|(_, i)| i);
                    eprintln!(
                        "core-engine: thumbs paused (retry in 2m) for {}: {safe}",
                        job.file_id
                    );
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "failed";
                        d.last_error = Some(safe);
                        d.retry_at_unix = Some(retry_at);
                        if let Some(c) = cp {
                            d.done = c.done;
                            d.total = c.total;
                            d.frames = c.frames;
                            d.last_progress_unix = c.modified_unix;
                        }
                    });
                }
                crate::thumbs_v2::GenOutcome::Failed(reason) => {
                    let safe = safe_thumb_reason(&reason);
                    let retry_at = self.skip_thumbs(&job.file_id);
                    let cp = crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id))
                        .map(|(_, i)| i);
                    eprintln!("core-engine: thumbs failed for {}: {safe}", job.file_id);
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "failed";
                        d.last_error = Some(safe);
                        d.retry_at_unix = Some(retry_at);
                        if let Some(c) = cp {
                            d.done = c.done;
                            d.total = c.total;
                            d.frames = c.frames;
                            d.last_progress_unix = c.modified_unix;
                        }
                    });
                }
            }
        }
        made
    }

    /// A TorBox file opened through the cache for thumbnails. Keyframe-index enforcement is
    /// handled once inside `thumbs_v2::generate` (`Options::require_index`) so the container
    /// is never parsed twice. Returns `Err((reason, transient))`.
    fn cloud_thumb_source(
        &self,
        torbox: Option<(u64, u64)>,
    ) -> Result<(Source, Arc<coreplayer::io::CachedFile>), (String, bool)> {
        let (tid, fid) = torbox.ok_or_else(|| ("missing cloud reference".to_string(), false))?;
        let tb = self
            .torbox
            .as_ref()
            .ok_or_else(|| ("TorBox not configured".to_string(), false))?;
        let cache = self
            .cache
            .as_ref()
            .ok_or_else(|| ("cloud cache disabled".to_string(), false))?;
        let (hash, size, _) = tb
            .file_identity(tid, fid)
            .ok_or_else(|| ("cloud file identity unavailable".to_string(), true))?;
        if hash.is_empty() || size == 0 {
            return Err(("empty cloud file identity".into(), false));
        }
        let (src, cf, _) = tb
            .open_cached_or_direct_source(Some(cache), tid, fid, ReadTier::ProbeOrThumb)
            .map_err(|e| {
                (
                    format!("opening cloud source: {}", e.kind()),
                    e.is_transient(),
                )
            })?;
        let cf = cf.ok_or_else(|| ("cloud source not cached".to_string(), false))?;
        Ok((src, cf))
    }

    fn skipped_thumbs(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.thumbs_v2_skip
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn skip_thumbs(&self, file_id: &str) -> i64 {
        self.skip_thumbs_for(file_id, 3600)
    }

    fn skip_thumbs_for(&self, file_id: &str, secs: u64) -> i64 {
        self.skipped_thumbs().insert(
            file_id.to_string(),
            Instant::now() + Duration::from_secs(secs),
        );
        crate::unix_now() + secs as i64
    }

    /// Quietly warms the opening or saved resume window (128 MiB) of up to 6 in-progress or
    /// recently added cloud-only files into the disk cache while idle. Yields immediately when
    /// `busy()` flips, skips files already warm on disk, and stops before pushing out watched
    /// cache entries. Returns how many files received fresh warm bytes.
    pub fn warm_cloud_heads(&self, busy: &dyn Fn() -> bool) -> usize {
        const IDLE_WARM_FILES: usize = 6;
        const IDLE_WARM_BYTES: u64 = 128 << 20;
        const WARM_RETRY_SECS: u64 = 600;
        const WARM_DONE_RECHECK_SECS: u64 = 1800;

        let (Some(tb), Some(cache)) = (&self.torbox, &self.cache) else {
            return 0;
        };
        if !cache.disk_ok() || busy() {
            return 0;
        }
        let max_bytes = cache.config().max_bytes;
        if max_bytes == 0 {
            return 0;
        }
        let jobs = match self.library.cloud_warm_targets(IDLE_WARM_FILES) {
            Ok(j) => j,
            Err(_) => return 0,
        };
        let now = Instant::now();
        {
            let mut skips = self
                .cloud_warm_skip
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            skips.retain(|_, (_, until)| *until > now);
        }
        let mut warmed = 0usize;
        for job in jobs {
            if busy() {
                break;
            }
            {
                let skips = self
                    .cloud_warm_skip
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if skips
                    .get(&job.file_id)
                    .is_some_and(|&(ms, until)| ms == job.resume_ms && until > Instant::now())
                {
                    continue;
                }
            }
            // Never push watched movies out of the cache just to speculatively warm.
            let ceiling = if job.resume_ms > 0 {
                max_bytes * 7 / 8
            } else {
                max_bytes * 3 / 4
            };
            if cache.disk_usage().saturating_add(IDLE_WARM_BYTES) > ceiling {
                continue;
            }
            let (tid, fid) = job.torbox;
            let (probe_src, Some(cf), cache_key) = (match tb.open_cached_or_direct_source(
                Some(cache),
                tid,
                fid,
                ReadTier::ProbeOrThumb,
            ) {
                Ok(v) => v,
                Err(_) => {
                    self.cloud_warm_skip
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(
                            job.file_id.clone(),
                            (
                                job.resume_ms,
                                Instant::now() + Duration::from_secs(WARM_RETRY_SECS),
                            ),
                        );
                    continue;
                }
            }) else {
                continue;
            };
            // Parse once on ProbeOrThumb so headers and seek index land on disk too.
            let start_offset = if job.resume_ms > 0 {
                match resolve_resume_offset(probe_src, job.resume_ms) {
                    Ok(Some(off)) => {
                        cf.set_resume_pos(Some(off));
                        off
                    }
                    Ok(None) => {
                        self.cloud_warm_skip
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                job.file_id.clone(),
                                (
                                    job.resume_ms,
                                    Instant::now() + Duration::from_secs(WARM_DONE_RECHECK_SECS),
                                ),
                            );
                        continue;
                    }
                    Err(_) => {
                        self.cloud_warm_skip
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                job.file_id.clone(),
                                (
                                    job.resume_ms,
                                    Instant::now() + Duration::from_secs(WARM_RETRY_SECS),
                                ),
                            );
                        continue;
                    }
                }
            } else {
                if cf.missing_bytes_in(0, 4 << 20) > 0 {
                    let _ = coreplayer::container::open_with_chunk(
                        probe_src,
                        crate::thumbs_v2::OPEN_CHUNK,
                    );
                }
                0
            };
            if busy() {
                break;
            }
            match warm_cached_window(&cf, start_offset, IDLE_WARM_BYTES, busy) {
                Ok(did_work) => {
                    if did_work {
                        warmed += 1;
                        if let Some(ck) = &cache_key {
                            let held = cf.coverage().cached_bytes as i64;
                            let _ = self.library.upsert_sparse_cache(&job.file_id, ck, held);
                        }
                    }
                    if !busy() {
                        self.cloud_warm_skip
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                job.file_id.clone(),
                                (
                                    job.resume_ms,
                                    Instant::now() + Duration::from_secs(WARM_DONE_RECHECK_SECS),
                                ),
                            );
                    }
                }
                Err(_) => {
                    self.cloud_warm_skip
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(
                            job.file_id.clone(),
                            (
                                job.resume_ms,
                                Instant::now() + Duration::from_secs(WARM_RETRY_SECS),
                            ),
                        );
                }
            }
        }
        warmed
    }
}

/// Finds the byte offset of the keyframe at `resume_ms` using the container's index.
/// Returns `Ok(None)` if the container lacks a keyframe index.
fn resolve_resume_offset(src: Source, resume_ms: i64) -> coreplayer::Result<Option<u64>> {
    let mut demux = coreplayer::container::open_with_chunk(src, crate::thumbs_v2::OPEN_CHUNK)?;
    if demux.keyframes().is_empty() {
        return Ok(None);
    }
    demux.seek(coreplayer::Us::from_ms(resume_ms))?;
    match demux.read() {
        Ok(p) => Ok(Some(p.pos)),
        Err(coreplayer::Error::Eof) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Sequentially warms `[start_offset, start_offset + bytes)` of `cf` onto disk at low
/// `ReadAhead` priority, yielding immediately if `busy()` flips. Returns `Ok(true)` if fresh
/// bytes were fetched and flushed, `Ok(false)` if already warm or preempted.
pub(super) fn warm_cached_window(
    cf: &Arc<CachedFile>,
    start_offset: u64,
    bytes: u64,
    busy: &dyn Fn() -> bool,
) -> coreplayer::Result<bool> {
    let end = start_offset.saturating_add(bytes).min(cf.len());
    if start_offset >= end || cf.coverage().disk_degraded {
        return Ok(false);
    }
    let window = end - start_offset;
    if cf.missing_bytes_in(start_offset, window) <= window / 10 {
        return Ok(false);
    }
    let warm = cf.open_source(ReadTier::ReadAhead);
    warm.will_read(start_offset);
    let mut pos = start_offset;
    let mut buf = vec![0u8; 256 << 10];
    let mut fetched = false;
    while pos < end {
        if busy() || cf.coverage().disk_degraded {
            warm.cancel();
            return Ok(false);
        }
        let want = (end - pos).min(buf.len() as u64) as usize;
        let n = warm.read_at(pos, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        fetched = true;
        pos += n as u64;
    }
    drop(warm);
    if fetched {
        let _ = cf.flush(Duration::from_secs(10));
    }
    Ok(fetched)
}

/// Playback's thumbnail capture, writing beside the idle run's strips; it records the strips
/// it finishes in the library, and starts no checkpoint for a file the library dropped.
pub(super) fn thumb_capture(
    state: Option<&Path>,
    library: &Arc<Library>,
) -> crate::thumbs_capture::Capture {
    let capture = crate::thumbs_capture::Capture::new(
        state.map(|s| s.join("v2")),
        crate::thumbs_capture::CaptureOptions::default(),
    );
    let (known, finished) = (library.clone(), library.clone());
    capture.set_hooks(
        Arc::new(move |id: &str| known.get_file(id).ok().flatten().is_some()),
        Arc::new(move |id: &str, frames: usize| {
            let _ = finished.set_thumb_count(id, frames as i64);
        }),
    );
    capture
}

/// Redacts paths, URLs, and query strings from a thumbnail failure reason.
fn safe_thumb_reason(msg: &str) -> String {
    let mut out = String::new();
    for (i, w) in msg.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if w.contains("://") || w.contains('/') || w.contains('\\') || w.contains('?') {
            out.push_str("[redacted]");
        } else {
            out.push_str(w);
        }
    }
    out.chars().take(140).collect()
}
