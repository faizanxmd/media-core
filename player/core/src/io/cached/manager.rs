//! Cache folder ownership, disk budget accounting, eviction order, and file lifecycle.

use super::{CacheConfig, CachedFile, Core, Handle, EVICT_SLACK_MAX};
use crate::error::{Error, Result};
use crate::io::http::Url;
use crate::io::sparse::{self, CacheKey, ChunkTier, SparseFile};
use crate::io::HttpOptions;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

/// Owns a cache folder: its budget, and the files open in it.
#[derive(Clone)]
pub struct CacheManager {
    pub(super) mgr: Arc<Mgr>,
}

pub(super) struct Mgr {
    pub(super) cfg: CacheConfig,
    pub(super) punch: bool,
    disk_ok: bool,
    state: Mutex<MgrState>,
    closed: Condvar,
    evicting: Mutex<()>,
}

#[derive(Default)]
struct MgrState {
    active: HashMap<CacheKey, Active>,
    inactive: Vec<Inactive>,
    busy: HashSet<String>,
}

struct Active {
    handle: Weak<Handle>,
    core: Weak<Core>,
}

struct Inactive {
    stem: String,
    bytes: u64,
    used: SystemTime,
    stripped: bool,
}

pub(super) enum Room {
    Ok,
    Full,
    Floor,
}

impl CacheManager {
    /// Opens the cache folder (creating it). A folder that can't be written still gives a
    /// manager: its files then stream without a disk copy.
    pub fn new(cfg: CacheConfig) -> CacheManager {
        let disk_ok = fs::create_dir_all(&cfg.dir).is_ok() && writable(&cfg.dir);
        let punch = disk_ok && sparse::probe_punch_hole(&cfg.dir);
        let inactive = if disk_ok { scan(&cfg.dir) } else { Vec::new() };
        CacheManager {
            mgr: Arc::new(Mgr {
                cfg,
                punch,
                disk_ok,
                state: Mutex::new(MgrState {
                    active: HashMap::new(),
                    inactive,
                    busy: HashSet::new(),
                }),
                closed: Condvar::new(),
                evicting: Mutex::new(()),
            }),
        }
    }

    pub fn config(&self) -> &CacheConfig {
        &self.mgr.cfg
    }

    pub fn punch_hole_supported(&self) -> bool {
        self.mgr.punch
    }

    pub fn disk_ok(&self) -> bool {
        self.mgr.disk_ok
    }

    pub fn disk_usage(&self) -> u64 {
        self.mgr.lock().total()
    }

    /// Current coverage for a status request, including writes since the last checkpoint.
    pub fn cached_bytes(&self, key: &CacheKey) -> u64 {
        let active = self
            .mgr
            .lock()
            .active
            .get(key)
            .and_then(|a| a.core.upgrade());
        if let Some(core) = active {
            return core.lock().disk_bytes;
        }
        let cfg = self.config();
        SparseFile::saved_bytes(&cfg.dir, key, cfg.chunk_size.max(4096)).unwrap_or_default()
    }

    pub fn evict(&self, key: &CacheKey) -> bool {
        matches!(self.evict_inactive(key), Ok(Some(true)))
    }

    /// None means active. Keeps `open_with` excluded through both unlinks.
    pub fn evict_inactive(&self, key: &CacheKey) -> std::io::Result<Option<bool>> {
        let stem = key.file_stem();
        let mut s = self.mgr.lock();
        while s.busy.contains(&stem) {
            s = self
                .mgr
                .closed
                .wait_timeout(s, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if s.active.get(key).and_then(|a| a.core.upgrade()).is_some() {
            return Ok(None);
        }
        let mut removed = false;
        for ext in ["map", "data"] {
            match fs::remove_file(self.mgr.cfg.dir.join(format!("{stem}.{ext}"))) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        s.inactive.retain(|i| i.stem != stem);
        Ok(Some(removed))
    }

    pub fn open(&self, key: CacheKey, url: &str) -> Result<Arc<CachedFile>> {
        self.open_with(key, url, self.mgr.cfg.http.clone())
    }

    /// Opens `key` at `url`. A file already open is shared, and given this opener's link,
    /// headers and renewal; one that was cancelled or is closing is revived.
    pub fn open_with(
        &self,
        key: CacheKey,
        url: &str,
        http: HttpOptions,
    ) -> Result<Arc<CachedFile>> {
        let url = Url::parse(url)?;
        if key.size == 0 {
            return Err(Error::unsupported("an empty file"));
        }
        let stem = key.file_stem();
        let mut st = self.mgr.lock();
        loop {
            let found = st
                .active
                .get(&key)
                .map(|a| (a.core.upgrade(), a.handle.upgrade()));
            match found {
                Some((Some(core), held)) => {
                    let (handle, respawn) = {
                        let mut s = core.lock();
                        let respawn = core.revive(&mut s, url, &http);
                        let handle = match held {
                            Some(h) => h,
                            None => {
                                s.opener_gen += 1;
                                Arc::new(Handle {
                                    core: core.clone(),
                                    gen: s.opener_gen,
                                })
                            }
                        };
                        (handle, respawn)
                    };
                    if let Some(a) = st.active.get_mut(&key) {
                        a.handle = Arc::downgrade(&handle);
                    }
                    drop(st);
                    if respawn {
                        core.start_writer();
                    }
                    return Ok(Arc::new(CachedFile {
                        core,
                        _handle: handle,
                        halt: http.halt,
                    }));
                }
                Some((None, _)) => {
                    st.active.remove(&key);
                }
                None => {}
            }
            if !st.busy.contains(&stem) {
                break;
            }
            st = self
                .mgr
                .closed
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        st.busy.insert(stem.clone());
        st.inactive.retain(|i| i.stem != stem);
        drop(st);
        let cs = self.mgr.cfg.chunk_size.max(4096);
        let disk = if self.mgr.disk_ok {
            SparseFile::open(&self.mgr.cfg.dir, &key, cs).ok()
        } else {
            None
        };
        let core = Arc::new(Core::new(&self.mgr, key.clone(), url, &http, disk));
        let handle = Arc::new(Handle {
            core: core.clone(),
            gen: 0,
        });
        {
            let mut st = self.mgr.lock();
            st.busy.remove(&stem);
            st.active.insert(
                key,
                Active {
                    handle: Arc::downgrade(&handle),
                    core: Arc::downgrade(&core),
                },
            );
        }
        self.mgr.closed.notify_all();
        core.start_writer();
        Ok(Arc::new(CachedFile {
            core,
            _handle: handle,
            halt: http.halt,
        }))
    }

    pub fn wait_closed(&self, key: &CacheKey, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let mut st = self.mgr.lock();
        loop {
            let busy = st
                .active
                .get(key)
                .is_some_and(|a| a.core.strong_count() > 0);
            if !busy {
                return true;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            st = self
                .mgr
                .closed
                .wait_timeout(st, (until - now).min(Duration::from_millis(50)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl MgrState {
    fn total(&self) -> u64 {
        let open: u64 = self
            .active
            .values()
            .filter_map(|a| a.core.upgrade())
            .map(|c| c.charged.load(Ordering::Relaxed))
            .sum();
        open + self.inactive.iter().map(|i| i.bytes).sum::<u64>()
    }
}

impl Mgr {
    fn lock(&self) -> MutexGuard<'_, MgrState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Makes room for `need` more bytes within budget and above the free-space floor.
    pub(super) fn reserve(&self, need: u64) -> Room {
        enum Step {
            Strip(String),
            Remove(String, u64),
            Evict(Vec<Arc<Core>>, bool),
        }
        let cfg = &self.cfg;
        let slack = (cfg.max_bytes / 16).min(EVICT_SLACK_MAX);
        let free = sparse::free_space(&cfg.dir);
        let mut freed = 0u64;
        let mut one: Option<MutexGuard<'_, ()>> = None;
        let mut open_spec_gone = false;
        for _ in 0..256 {
            let (step, short, want, fail) = {
                let mut st = self.lock();
                let total = st.total();
                let floor_short = free.map_or(0, |f| {
                    need.saturating_add(cfg.min_free_bytes)
                        .saturating_sub(f.saturating_add(freed))
                });
                let over = total.saturating_add(need).saturating_sub(cfg.max_bytes);
                if floor_short == 0 && over == 0 {
                    return Room::Ok;
                }
                let fail = if floor_short > 0 {
                    Room::Floor
                } else {
                    Room::Full
                };
                if floor_short > total {
                    return Room::Floor;
                }
                if one.is_none() {
                    drop(st);
                    one = Some(self.evicting.lock().unwrap_or_else(|p| p.into_inner()));
                    continue;
                }
                let short = over.max(floor_short);
                let want = short + slack;
                let open_cores = |st: &MgrState| {
                    st.active
                        .values()
                        .filter_map(|a| a.core.upgrade())
                        .collect::<Vec<_>>()
                };
                let unstripped = (0..st.inactive.len())
                    .filter(|&i| !st.inactive[i].stripped)
                    .filter(|&i| !st.busy.contains(&st.inactive[i].stem))
                    .min_by_key(|&i| st.inactive[i].used);
                let oldest = (0..st.inactive.len())
                    .filter(|&i| !st.busy.contains(&st.inactive[i].stem))
                    .min_by_key(|&i| st.inactive[i].used);
                match (self.punch, unstripped, oldest) {
                    (true, Some(i), _) => {
                        st.inactive[i].stripped = true;
                        let stem = st.inactive[i].stem.clone();
                        st.busy.insert(stem.clone());
                        (Step::Strip(stem), short, want, fail)
                    }
                    (true, _, _) if !open_spec_gone => {
                        (Step::Evict(open_cores(&st), true), short, want, fail)
                    }
                    (_, _, Some(i)) => {
                        let gone = st.inactive.remove(i);
                        st.busy.insert(gone.stem.clone());
                        (Step::Remove(gone.stem, gone.bytes), short, want, fail)
                    }
                    (false, _, None) => return fail,
                    (true, _, None) => (Step::Evict(open_cores(&st), false), short, want, fail),
                }
            };
            match step {
                Step::Strip(stem) => {
                    let _ = sparse::strip_closed(
                        &cfg.dir,
                        &stem,
                        cfg.chunk_size.max(4096),
                        ChunkTier::ProbeOrThumb,
                        cfg.keep_head_bytes,
                        cfg.keep_tail_bytes,
                    );
                    let held = fs::metadata(cfg.dir.join(format!("{stem}.data")))
                        .ok()
                        .map(|m| m.blocks() * 512);
                    let mut st = self.lock();
                    st.busy.remove(&stem);
                    if let (Some(e), Some(held)) =
                        (st.inactive.iter_mut().find(|i| i.stem == stem), held)
                    {
                        freed = freed.saturating_add(e.bytes.saturating_sub(held));
                        e.bytes = held;
                    }
                    drop(st);
                    self.closed.notify_all();
                }
                Step::Remove(stem, bytes) => {
                    let _ = fs::remove_file(cfg.dir.join(format!("{stem}.data")));
                    let _ = fs::remove_file(cfg.dir.join(format!("{stem}.map")));
                    self.lock().busy.remove(&stem);
                    self.closed.notify_all();
                    freed = freed.saturating_add(bytes);
                }
                Step::Evict(cores, spec_only) => {
                    let victim = cores
                        .iter()
                        .filter_map(|c| c.best_victim().map(|r| (r, c)))
                        .filter(|(r, _)| !spec_only || r.0 == ChunkTier::ProbeOrThumb as u8)
                        .max_by_key(|(r, _)| *r)
                        .map(|(_, c)| c);
                    let n = victim.map_or(0, |v| v.evict_batch(short, want, self.punch));
                    if n == 0 {
                        if spec_only {
                            open_spec_gone = true;
                            continue;
                        }
                        return fail;
                    }
                    freed = freed.saturating_add(n);
                }
            }
        }
        Room::Full
    }

    /// A file's coordinator finished (closed, writes done): move it to inactive accounting.
    pub(super) fn retire(&self, core: &Arc<Core>) {
        let stem = core.key.file_stem();
        {
            let mut st = self.lock();
            let mine = st
                .active
                .get(&core.key)
                .is_some_and(|a| std::ptr::eq(a.core.as_ptr(), Arc::as_ptr(core)));
            if !mine || !core.lock().retired() {
                drop(st);
                self.closed.notify_all();
                return;
            }
            st.active.remove(&core.key);
            st.busy.insert(stem.clone());
        }
        drop(core.disk().take());
        let mut st = self.lock();
        st.busy.remove(&stem);
        if core.data_file.is_some() {
            st.inactive.retain(|i| i.stem != stem);
            st.inactive.push(Inactive {
                stem,
                bytes: core.charged.load(Ordering::Relaxed),
                used: SystemTime::now(),
                stripped: false,
            });
        }
        drop(st);
        self.closed.notify_all();
    }
}

fn writable(dir: &Path) -> bool {
    let p = dir.join(format!(".write-probe-{}", std::process::id()));
    File::create_new(&p).is_ok() && fs::remove_file(&p).is_ok()
}

fn scan(dir: &Path) -> Vec<Inactive> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut maps = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some((_, digest)) = name.strip_prefix("mc2-").and_then(|n| n.rsplit_once('-')) else {
            continue;
        };
        let Some((hash, _)) = digest.split_once('.') else {
            continue;
        };
        if hash.len() != 16
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || !e.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        if name.ends_with(".map.tmp") {
            let _ = fs::remove_file(e.path());
        } else if let Some(stem) = name.strip_suffix(".data") {
            let Ok(md) = e.metadata() else { continue };
            let used = fs::metadata(dir.join(format!("{stem}.map")))
                .and_then(|m| m.modified())
                .or_else(|_| md.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(Inactive {
                stem: stem.to_string(),
                bytes: md.blocks() * 512,
                used,
                stripped: false,
            });
        } else if let Some(stem) = name.strip_suffix(".map") {
            maps.push(stem.to_string());
        }
    }
    for stem in maps {
        if !out.iter().any(|i| i.stem == stem) {
            let _ = fs::remove_file(dir.join(format!("{stem}.map")));
        }
    }
    out
}
