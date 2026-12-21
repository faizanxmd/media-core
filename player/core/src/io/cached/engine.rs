//! Per-file cache coordinator: memory ring, disk reads/eviction, read path, and HTTP fetches.

use super::manager::Mgr;
use super::{
    ahead_cap, copy_error, private_dropped, Core, MemBlock, Pins, ReadTier, Retry, St, Who,
    NEAR_RUN_MAX, NO_CHUNK, OWNER_IDLE, PROGRESS_STEP, RENEW_EVERY, SHORT_FIRST_TRY,
};
use crate::error::{Error, Result};
use crate::io::http::{abort, Reply, Request, Response, Url};
use crate::io::sparse::{self, CacheKey, ChunkTier, SparseFile};
use crate::io::{HttpOptions, SourceStats, UpstreamEvent, UpstreamStats};
use std::collections::{HashMap, VecDeque};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

impl Core {
    pub(super) fn new(
        mgr: &Arc<Mgr>,
        key: CacheKey,
        url: Url,
        http: &HttpOptions,
        disk: Option<SparseFile>,
    ) -> Core {
        let cfg = mgr.cfg.clone();
        let cs = cfg.chunk_size.max(4096) as u64;
        let len = key.size;
        let nchunks = len.div_ceil(cs);
        let data_file = disk.as_ref().and_then(|d| d.data_file().try_clone().ok());
        let disk = if data_file.is_some() { disk } else { None };
        let (disk_map, disk_bytes, disk_chunks) = match &disk {
            Some(d) => (d.raw_states().to_vec(), d.present_bytes(), d.present()),
            None => (vec![0; nchunks as usize], 0, 0),
        };
        let charged = data_file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.blocks() * 512);
        Core {
            st: Mutex::new(St {
                asked: url.clone(),
                url,
                headers: http.headers.clone(),
                renew: http.renew.clone(),
                renewed_at: None,
                opener_gen: 0,
                mem: HashMap::new(),
                mem_used: 0,
                tick: 0,
                dirty: VecDeque::new(),
                disk_map,
                disk_bytes,
                disk_chunks,
                disk_epoch: 0,
                tiers_changed: false,
                disk_degraded: data_file.is_none(),
                disk_full: false,
                writes_dropped: 0,
                flush_req: 0,
                flushed: 0,
                writer_gone: data_file.is_none(),
                stream_alive: false,
                stream_at: len,
                gen: 0,
                stream_sock: None,
                filling: None,
                filling_tier: ChunkTier::ReadAhead,
                read_pos: 0,
                owner: None,
                owner_seen: Instant::now(),
                resting_prewarm: None,
                stream_bytes: 0,
                stream_error: None,
                run_from: 0,
                play_pos: None,
                resume_pos: None,
                playing: false,
                speed: 0,
                rate_at: Instant::now(),
                rate_bytes: 0,
                inflight: HashMap::new(),
                short_busy: false,
                short_by_prefetch: false,
                short_waiters: 0,
                short_bytes: 0,
                direct: HashMap::new(),
                next_id: 0,
                prefetch: VecDeque::new(),
                landing_gen: 0,
                prefetcher_alive: false,
                cancelled: false,
                closing: false,
                refused: None,
                error: None,
                stats: SourceStats {
                    upstream: Some(UpstreamStats::default()),
                    ..SourceStats::default()
                },
                upstream_events: VecDeque::new(),
                upstream_seq: 0,
            }),
            key,
            len,
            cs,
            nchunks,
            opts: http.clone(),
            cfg,
            mgr: Arc::downgrade(mgr),
            punch: mgr.punch,
            data: Condvar::new(),
            data_waiters: AtomicU32::new(0),
            wake: Condvar::new(),
            work: Condvar::new(),
            disk: Mutex::new(disk),
            data_file,
            charged: AtomicU64::new(charged),
            prefetch_yield: AtomicU64::new(0),
            #[cfg(test)]
            fail_writes: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn disk(&self) -> MutexGuard<'_, Option<SparseFile>> {
        self.disk.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn chunk_len(&self, idx: u64) -> u64 {
        self.cs.min(self.len.saturating_sub(idx * self.cs))
    }

    pub(super) fn revive(&self, s: &mut St, url: Url, http: &HttpOptions) -> bool {
        if s.cancelled || s.closing {
            s.cancelled = false;
            s.closing = false;
            s.gen += 1;
            s.owner = None;
            s.resting_prewarm = None;
        }
        let moved = s.asked != url;
        if moved {
            s.asked = url.clone();
            s.url = url;
            s.renewed_at = None;
        }
        if moved || !http.headers.is_empty() {
            s.headers = http.headers.clone();
        }
        if http.renew.is_some() {
            s.renew = http.renew.clone();
        }
        s.refused = None;
        s.stream_error = None;
        let respawn = self.data_file.is_some() && s.writer_gone;
        if respawn {
            s.writer_gone = false;
        }
        respawn
    }

    pub(super) fn release_owner(&self, id: u64) {
        let mut s = self.lock();
        let mut changed = false;
        if s.owner.is_some_and(|(o, _)| o == id) {
            s.owner = None;
            changed = true;
        }
        if s.resting_prewarm == Some(id) {
            s.resting_prewarm = None;
            changed = true;
        }
        if changed {
            self.wake.notify_all();
        }
    }

    pub(super) fn yield_prewarm(self: &Arc<Self>, id: u64) {
        let mut s = self.lock();
        if !s.owner.is_some_and(|(o, _)| o == id) {
            return;
        }
        s.owner = None;
        let prewarm = self.cfg.prewarm_ahead_bytes.min(self.ahead_cap(&s));
        if prewarm == 0 {
            self.wake.notify_all();
            return;
        }
        s.resting_prewarm = Some(id);
        if !s.stream_alive && !s.cancelled && s.read_pos < self.len {
            let idx = s.read_pos / self.cs;
            let span = (prewarm / self.cs).max(1);
            let mut first = idx;
            while first < self.nchunks && first - idx < span && self.has_chunk(&s, first) {
                first += 1;
            }
            let at = (first * self.cs).min(self.len);
            if at < s.read_pos.saturating_add(prewarm) && at < self.len {
                s.gen += 1;
                s.stream_at = at;
                s.filling = None;
                let me = self.clone();
                if thread::Builder::new()
                    .name("cp-cache-stream".into())
                    .spawn(move || me.stream())
                    .is_ok()
                {
                    s.stream_alive = true;
                }
            }
        }
        self.wake.notify_all();
    }

    pub(super) fn may_steer(&self, s: &St, id: u64, tier: ReadTier) -> bool {
        match s.owner {
            None => true,
            Some((o, _)) if o == id => true,
            Some((_, ot)) => {
                (tier == ReadTier::Playback && ot != ReadTier::Playback)
                    || s.owner_seen.elapsed() >= OWNER_IDLE
            }
        }
    }

    pub(super) fn stats(&self) -> SourceStats {
        let s = self.lock();
        SourceStats {
            cached: s.mem_used as u64,
            ..s.stats
        }
    }

    pub(super) fn upstream_events(&self, since_seq: u64) -> (Vec<UpstreamEvent>, u64, u64) {
        let s = self.lock();
        let next = s.upstream_seq;
        let first_kept = s.upstream_events.front().map_or(next + 1, |e| e.seq);
        let dropped = first_kept.saturating_sub(since_seq.saturating_add(1));
        let events = s
            .upstream_events
            .iter()
            .filter(|e| e.seq > since_seq)
            .cloned()
            .collect();
        (events, next, dropped)
    }

    pub(super) fn cancel(&self) {
        let mut s = self.lock();
        s.cancelled = true;
        if let Some(sock) = s.stream_sock.take() {
            abort(&sock);
        }
        for (_, sock) in s.direct.values() {
            abort(sock);
        }
        drop(s);
        self.data.notify_all();
        self.wake.notify_all();
        self.work.notify_all();
    }

    pub(super) fn close(self: &Arc<Self>, gen: u64) {
        let done = {
            let mut s = self.lock();
            if s.opener_gen != gen {
                return;
            }
            s.closing = true;
            s.writer_gone
        };
        self.cancel();
        if done {
            if let Some(m) = self.mgr.upgrade() {
                m.retire(self);
            }
        }
    }

    pub(super) fn wake_source(&self, id: u64) {
        let s = self.lock();
        for (who, sock) in s.direct.values() {
            if *who == id {
                abort(sock);
            }
        }
        drop(s);
        self.data.notify_all();
    }

    pub(super) fn has_chunk(&self, s: &St, idx: u64) -> bool {
        s.mem.contains_key(&idx) || s.disk_map.get(idx as usize).is_some_and(|&v| v != 0)
    }

    pub(super) fn promote(&self, s: &mut St, idx: u64, tier: ChunkTier) {
        if let Some(b) = s.mem.get_mut(&idx) {
            b.tier = b.tier.best(tier);
        }
        if s.filling.as_ref().is_some_and(|(f, _)| *f == idx) {
            s.filling_tier = s.filling_tier.best(tier);
        }
        if let Some(v) = s.disk_map.get_mut(idx as usize) {
            if *v > tier as u8 {
                *v = tier as u8;
                s.tiers_changed = true;
            }
        }
    }

    fn advance(&self, s: &mut St, who: &Who, offset: u64, n: usize) {
        if !self.may_steer(s, who.id, who.tier) {
            return;
        }
        let nearby = self.ahead_cap(s).min(NEAR_RUN_MAX);
        let in_run = offset <= s.read_pos.saturating_add(nearby);
        if in_run && offset + n as u64 > s.read_pos {
            s.owner = Some((who.id, who.tier));
            s.owner_seen = Instant::now();
            s.resting_prewarm = None;
            s.read_pos = offset + n as u64;
            s.playing = true;
            self.wake.notify_all();
        }
    }

    fn mem_read(&self, s: &mut St, idx: u64, from: usize, buf: &mut [u8]) -> Option<usize> {
        s.tick += 1;
        let tick = s.tick;
        if let Some(b) = s.mem.get_mut(&idx) {
            b.used_at = tick;
            if from >= b.data.len() {
                return None;
            }
            let n = buf.len().min(b.data.len() - from);
            buf[..n].copy_from_slice(&b.data[from..from + n]);
            return Some(n);
        }
        if let Some((f, v)) = &s.filling {
            if *f == idx && v.len() > from {
                let n = buf.len().min(v.len() - from);
                buf[..n].copy_from_slice(&v[from..from + n]);
                return Some(n);
            }
        }
        None
    }

    pub(super) fn insert(&self, s: &mut St, idx: u64, data: Arc<Vec<u8>>, tier: ChunkTier) {
        s.tick += 1;
        let tick = s.tick;
        if let Some(b) = s.mem.get_mut(&idx) {
            b.tier = b.tier.best(tier);
            b.used_at = tick;
            return;
        }
        let on_disk = s.disk_map.get(idx as usize).is_some_and(|&v| v != 0);
        let dirty = !s.disk_degraded && !on_disk && !s.closing;
        s.mem_used += data.len();
        s.mem.insert(
            idx,
            MemBlock {
                data,
                tier,
                dirty,
                used_at: tick,
            },
        );
        if dirty {
            s.dirty.push_back(idx);
            self.work.notify_all();
        } else if on_disk {
            self.promote(s, idx, tier);
        }
        self.trim(s, idx);
    }

    /// Drops chunks from memory until within `mem_ring_bytes` in a single pass per eviction:
    /// (0) clean outside window & on disk (LRU), (1) clean outside window (LRU),
    /// (2) clean inside window & on disk (farthest ahead), (3) remaining clean (LRU),
    /// or oldest dirty chunk if twice over cap.
    pub(super) fn trim(&self, s: &mut St, keep: u64) {
        let cap = self.cfg.mem_ring_bytes.max(self.cs as usize * 4);
        let win_lo = s.read_pos / self.cs;
        let win_hi = s.read_pos.saturating_add(self.ahead_cap(s)) / self.cs;
        while s.mem_used > cap {
            let mut victim = s
                .mem
                .iter()
                .filter(|(&k, b)| k != keep && k != win_lo && !b.dirty)
                .min_by_key(|(&k, b)| {
                    let in_win = (win_lo..=win_hi).contains(&k);
                    let on_disk = s.disk_map[k as usize] != 0;
                    let class = (in_win as u8) * 2 + (!on_disk as u8);
                    let tie = if class == 2 { u64::MAX - k } else { b.used_at };
                    (class, tie)
                })
                .map(|(&k, _)| k);
            if victim.is_none() && s.mem_used > cap * 2 {
                let mut kept = false;
                while let Some(k) = s.dirty.pop_front() {
                    if k == keep {
                        kept = true;
                        continue;
                    }
                    if s.mem.get(&k).is_some_and(|b| b.dirty) {
                        victim = Some(k);
                        s.writes_dropped += 1;
                        break;
                    }
                }
                if kept {
                    s.dirty.push_front(keep);
                }
            }
            let Some(v) = victim else { break };
            if let Some(b) = s.mem.remove(&v) {
                s.mem_used -= b.data.len();
            }
        }
    }

    pub(super) fn degrade(&self, s: &mut St, why: &str) {
        if !s.disk_degraded {
            s.disk_degraded = true;
            s.error = Some(format!("cache disk: {why}"));
        }
        s.dirty.clear();
        for b in s.mem.values_mut() {
            b.dirty = false;
        }
        self.trim(s, u64::MAX);
        self.data.notify_all();
        self.wake.notify_all();
    }

    pub(super) fn pins(&self, s: &St) -> Pins {
        let read = s.read_pos;
        let play = s.play_pos.unwrap_or(read);
        // The whole cushion, not `ahead`: that is short after a seek or between owners, and
        // what is already banked in front of the viewer must outlast it.
        let ahead = ahead_cap(&self.cfg, self.cs, s.disk_degraded);
        // Always leave room to write: a small cache cannot keep the full stretch behind.
        let back = self.cfg.back_pin_bytes.min(self.cfg.max_bytes / 4);
        Pins {
            playing: s.playing && !s.closing,
            lo: play.min(read).saturating_sub(back),
            hi: read.saturating_add(ahead).max(play + 1),
            head_end: self.cfg.keep_head_bytes,
            tail_start: self.len.saturating_sub(self.cfg.keep_tail_bytes),
            resume: s
                .resume_pos
                .map(|r| (r, r + self.cfg.keep_head_bytes.max(self.cs))),
            anchor: play,
        }
    }

    pub(super) fn best_victim(&self) -> Option<(u8, u64)> {
        let s = self.lock();
        if s.retired() {
            return None;
        }
        let pins = self.pins(&s);
        let mut best = None;
        for (i, &t) in s.disk_map.iter().enumerate() {
            if t == 0 {
                continue;
            }
            let start = i as u64 * self.cs;
            if let Some(r) = pins.rank(start, start + self.chunk_len(i as u64), t) {
                if best.is_none_or(|b| r > b) {
                    best = Some(r);
                }
            }
        }
        best
    }

    pub(super) fn evict_batch(&self, need: u64, want: u64, punch: bool) -> u64 {
        let idxs: Vec<u64> = {
            let mut s = self.lock();
            if s.retired() {
                return 0;
            }
            let pins = self.pins(&s);
            let mut cands: Vec<((u8, u64), u64)> = s
                .disk_map
                .iter()
                .enumerate()
                .filter(|(_, &t)| t != 0)
                .filter_map(|(i, &t)| {
                    let start = i as u64 * self.cs;
                    pins.rank(start, start + self.chunk_len(i as u64), t)
                        .map(|r| (r, i as u64))
                })
                .collect();
            let most = (want.max(need).div_ceil(self.cs) as usize).max(1);
            if cands.len() > most {
                cands.select_nth_unstable_by(most - 1, |a, b| b.0.cmp(&a.0));
                cands.truncate(most);
            }
            cands.sort_unstable_by_key(|c| std::cmp::Reverse(c.0));
            let top = cands.first().map(|c| c.0 .0);
            let mut freed = 0;
            let mut idxs = Vec::new();
            for (rank, i) in cands {
                if Some(rank.0) != top || freed >= want.max(need) {
                    break;
                }
                freed += self.chunk_len(i);
                idxs.push(i);
            }
            for &i in &idxs {
                s.disk_map[i as usize] = 0;
                s.disk_chunks -= 1;
                s.disk_bytes -= self.chunk_len(i);
            }
            if !idxs.is_empty() {
                s.disk_epoch += 1;
            }
            idxs
        };
        if idxs.is_empty() {
            return 0;
        }
        let freed = {
            let mut d = self.disk();
            match d.as_mut() {
                Some(f) => f.evict_many(&idxs, punch),
                None => Ok(0),
            }
        };
        match freed {
            Ok(n) if punch => {
                let mut c = self.charged.load(Ordering::Relaxed);
                while let Err(now) = self.charged.compare_exchange_weak(
                    c,
                    c.saturating_sub(n),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    c = now;
                }
                n
            }
            Ok(_) => 0,
            Err(e) => {
                let mut s = self.lock();
                self.degrade(&mut s, &e.to_string());
                0
            }
        }
    }

    fn disk_read(&self, idx: u64, from: usize, buf: &mut [u8]) -> std::io::Result<usize> {
        match &self.data_file {
            Some(f) => sparse::read_exact_at(f, idx * self.cs, self.chunk_len(idx), from, buf),
            None => Ok(0),
        }
    }

    pub(super) fn ahead_cap(&self, s: &St) -> u64 {
        ahead_cap(&self.cfg, self.cs, s.disk_degraded || s.disk_full)
    }

    pub(super) fn ahead(&self, s: &St) -> u64 {
        let cap = self.ahead_cap(s);
        if let Some((_, tier)) = s.owner {
            if tier != ReadTier::Playback {
                return (self.cs * 16).min(cap);
            }
            let start = (self.cs * 4).min(cap);
            let consumed = s.read_pos.saturating_sub(s.run_from);
            return start.saturating_add(consumed.saturating_mul(8)).min(cap);
        }
        if s.resting_prewarm.is_some() {
            return self.cfg.prewarm_ahead_bytes.min(cap);
        }
        0
    }

    fn near(&self, s: &St, secs: f64, most: u64) -> u64 {
        if s.speed == 0 {
            return most;
        }
        let by_speed = (s.speed as f64 * secs) as u64;
        by_speed.clamp(self.cs * 2, most.max(self.cs * 2))
    }

    pub(super) fn stream_reaches(&self, s: &St, offset: u64, near: u64) -> bool {
        s.stream_alive
            && s.stream_at < self.len
            && offset / self.cs >= s.stream_at / self.cs
            && offset < s.stream_at + near
    }

    pub(super) fn redirect(
        self: &Arc<Self>,
        s: &mut St,
        offset: u64,
        by: Option<(u64, ReadTier)>,
    ) -> Result<()> {
        if s.cancelled {
            return Ok(());
        }
        let cs = self.cs;
        let cap = self.ahead_cap(s);
        let nearby = cap.min(NEAR_RUN_MAX);
        let offset = offset.min(self.len);
        let jumped = offset.saturating_add(cs) < s.read_pos || offset > s.read_pos + nearby;
        if jumped {
            s.play_pos = None;
        }
        if let Some(o) = by {
            s.owner = Some(o);
            s.owner_seen = Instant::now();
            s.resting_prewarm = None;
        }
        s.read_pos = offset;
        s.playing = true;
        let idx = offset / cs;
        let span = (cap / cs).max(1);
        let mut first = idx;
        while first < self.nchunks && first - idx < span && self.has_chunk(s, first) {
            first += 1;
        }
        let most = (nearby / 4).max(cs * 4);
        let near = self.near(s, 0.5, most);
        let at = (first * cs).min(self.len);
        if s.stream_alive && (at == s.stream_at || self.stream_reaches(s, at, near)) {
            // The run now starts no later than here, so read-ahead grows from this reader.
            s.run_from = s.run_from.min(offset);
            self.wake.notify_all();
            return Ok(());
        }
        s.gen += 1;
        s.stream_at = at;
        s.run_from = offset;
        s.filling = None;
        if let Some(sock) = s.stream_sock.take() {
            abort(&sock);
        }
        if !s.stream_alive {
            let me = self.clone();
            thread::Builder::new()
                .name("cp-cache-stream".into())
                .spawn(move || me.stream())
                .map_err(Error::Io)?;
            s.stream_alive = true;
        }
        self.wake.notify_all();
        Ok(())
    }

    fn progress(&self, s: &St, idx: u64, slot: bool) -> [u64; 4] {
        let heading = s.stream_alive && s.stream_at <= (idx + 1) * self.cs;
        [
            if heading { s.stream_bytes } else { 0 },
            match &s.filling {
                Some((f, v)) if *f == idx => v.len() as u64,
                _ => 0,
            },
            s.inflight.get(&idx).copied().unwrap_or(0),
            if slot { s.short_bytes } else { 0 },
        ]
    }

    fn wait_data<'a>(
        &self,
        s: MutexGuard<'a, St>,
        deadline: &mut Instant,
        seen: &mut [u64; 4],
        idx: u64,
        slot: bool,
    ) -> Result<MutexGuard<'a, St>> {
        let now = Instant::now();
        let p = self.progress(&s, idx, slot);
        if p != *seen {
            *seen = p;
            *deadline = now + self.opts.read_timeout;
        }
        if now >= *deadline {
            let why = s
                .error
                .clone()
                .unwrap_or_else(|| "no data from the server".into());
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                why,
            )));
        }
        self.data_waiters.fetch_add(1, Ordering::Relaxed);
        let s = self
            .data
            .wait_timeout(s, (*deadline - now).min(Duration::from_millis(250)))
            .unwrap_or_else(|e| e.into_inner())
            .0;
        self.data_waiters.fetch_sub(1, Ordering::Relaxed);
        Ok(s)
    }

    pub(super) fn read_at(
        self: &Arc<Self>,
        who: &Who,
        offset: u64,
        buf: &mut [u8],
        missed: &mut bool,
    ) -> Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = (self.len - offset).min(buf.len() as u64) as usize;
        let buf = &mut buf[..want];
        let cs = self.cs;
        let idx = offset / cs;
        let from = (offset - idx * cs) as usize;
        let tier = who.tier.chunk_tier();
        let seq = who.tier.sequential();
        let mut deadline = Instant::now() + self.opts.read_timeout;
        let mut s = self.lock();
        let mut seen = self.progress(&s, idx, false);
        let mut pointed: Option<u64> = None;
        loop {
            if s.cancelled || who.gone() {
                return Err(Error::Cancelled);
            }
            if s.owner.is_some_and(|(o, _)| o == who.id) {
                s.owner_seen = Instant::now();
            }
            if let Some(n) = self.mem_read(&mut s, idx, from, buf) {
                s.stats.mem_bytes += n as u64;
                self.promote(&mut s, idx, tier);
                if seq {
                    self.advance(&mut s, who, offset, n);
                }
                return Ok(n);
            }
            if s.disk_map.get(idx as usize).is_some_and(|&v| v != 0) {
                let epoch = s.disk_epoch;
                drop(s);
                let r = self.disk_read(idx, from, buf);
                s = self.lock();
                match r {
                    Ok(n) if n > 0 && s.disk_epoch == epoch => {
                        s.stats.disk_bytes += n as u64;
                        self.promote(&mut s, idx, tier);
                        if seq {
                            self.advance(&mut s, who, offset, n);
                        }
                        return Ok(n);
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        if s.disk_map[idx as usize] != 0 {
                            s.disk_map[idx as usize] = 0;
                            s.disk_chunks -= 1;
                            s.disk_bytes -= self.chunk_len(idx);
                        }
                        self.degrade(&mut s, &e.to_string());
                        continue;
                    }
                }
            }
            if let Some(m) = &s.refused {
                return Err(Error::Refused(m.clone()));
            }
            *missed = true;
            if s.inflight.contains_key(&idx) {
                s = self.wait_data(s, &mut deadline, &mut seen, idx, false)?;
                continue;
            }
            if seq {
                if let (Some(g), Some((eg, e))) = (pointed, &s.stream_error) {
                    if *eg == g && !s.stream_alive {
                        return Err(copy_error(e));
                    }
                }
                let mine = self.may_steer(&s, who.id, who.tier);
                let nearby = self.ahead_cap(&s).min(NEAR_RUN_MAX);
                let most = (nearby / 2).max(cs * 8);
                let near = self.near(&s, 1.0, most);
                if self.stream_reaches(&s, offset, near) {
                    if mine && offset > s.read_pos {
                        s.owner = Some((who.id, who.tier));
                        s.owner_seen = Instant::now();
                        s.resting_prewarm = None;
                        s.read_pos = offset;
                    }
                    self.wake.notify_all();
                    s = self.wait_data(s, &mut deadline, &mut seen, idx, false)?;
                    continue;
                }
                let in_order = offset >= s.read_pos && offset < s.read_pos + cs * 2;
                let last = who.last_direct.load(Ordering::Relaxed);
                let chained = last != NO_CHUNK && last.wrapping_add(1) == idx;
                if mine && (in_order || chained) {
                    who.last_direct.store(NO_CHUNK, Ordering::Relaxed);
                    self.redirect(&mut s, offset, Some((who.id, who.tier)))?;
                    pointed = Some(s.gen);
                    continue;
                }
            }
            if s.short_busy {
                if s.short_by_prefetch {
                    self.prefetch_yield.fetch_add(1, Ordering::AcqRel);
                    for (w, sock) in s.direct.values() {
                        if *w == 0 {
                            abort(sock);
                        }
                    }
                    self.data.notify_all();
                }
                s.short_waiters += 1;
                let r = self.wait_data(s, &mut deadline, &mut seen, idx, true);
                match r {
                    Ok(g) => {
                        s = g;
                        s.short_waiters -= 1;
                    }
                    Err(e) => {
                        self.lock().short_waiters -= 1;
                        return Err(e);
                    }
                }
                continue;
            }
            let mut n = 1;
            if who.tier != ReadTier::ProbeOrThumb {
                let next = idx + 1;
                if next < self.nchunks
                    && !self.has_chunk(&s, next)
                    && !s.inflight.contains_key(&next)
                {
                    n = 2;
                }
            }
            s.short_busy = true;
            s.short_by_prefetch = false;
            for k in idx..idx + n {
                s.inflight.insert(k, 0);
            }
            if seq {
                who.last_direct.store(idx + n - 1, Ordering::Relaxed);
            }
            drop(s);
            let got = self.fetch_chunks(idx, n, who);
            s = self.lock();
            s.short_busy = false;
            for k in idx..idx + n {
                s.inflight.remove(&k);
            }
            self.data.notify_all();
            let blocks = got?;
            let first = blocks[0].clone();
            for (i, b) in blocks.into_iter().enumerate() {
                self.insert(&mut s, idx + i as u64, b, tier);
            }
            let n = first.len().saturating_sub(from).min(buf.len());
            buf[..n].copy_from_slice(&first[from..from + n]);
            if n > 0 {
                return Ok(n);
            }
        }
    }

    fn headers_for(&self, s: &St, url: &Url) -> Vec<(String, String)> {
        if url.same_server(&s.asked) {
            s.headers.clone()
        } else {
            private_dropped(&s.headers)
        }
    }

    pub(super) fn request(
        &self,
        from: u64,
        to: Option<u64>,
        read_timeout: Duration,
        mut on_sock: impl FnMut(&TcpStream),
    ) -> Result<(Url, Response)> {
        let asked_at = Instant::now();
        let mut hops = 0;
        loop {
            let (url, headers) = {
                let s = self.lock();
                if s.cancelled {
                    return Err(Error::Cancelled);
                }
                (s.url.clone(), self.headers_for(&s, &s.url))
            };
            let reply = Request {
                url: &url,
                headers: &headers,
                from,
                to,
                connect_timeout: self.opts.connect_timeout,
                read_timeout,
            }
            .exchange(&mut on_sock);
            if matches!(reply, Ok(Reply::Body(_))) {
                let ms = asked_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
                let mut s = self.lock();
                if let Some(u) = s.stats.upstream.as_mut() {
                    u.answered += 1;
                    u.first_byte_ms_total += ms as u64;
                    u.first_byte_ms_last = ms;
                    u.first_byte_ms_max = u.first_byte_ms_max.max(ms);
                }
                let range_desc = match to {
                    Some(end) => format!("len={}", end.saturating_sub(from) + 1),
                    None => "open".into(),
                };
                s.record_upstream(
                    "upstream_resp",
                    format!("first_byte_ms={ms} from={from} {range_desc}"),
                );
            } else if let Err(ref e) = reply {
                if !matches!(e, Error::Cancelled) {
                    let ms = asked_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    let mut s = self.lock();
                    s.record_upstream(
                        "upstream_fail",
                        format!("kind={} wait_ms={ms} from={from}", e.kind()),
                    );
                }
            }
            let reply = match reply {
                Err(Error::Eof) => {
                    return Err(Error::Refused(
                        "416: the server has no bytes where this file has them".into(),
                    ))
                }
                r => r?,
            };
            match reply {
                Reply::Body(r) => {
                    if r.total.is_some_and(|t| t != self.len) {
                        return Err(Error::Refused(
                            "the file at this link is not the one cached".into(),
                        ));
                    }
                    return Ok((url, r));
                }
                Reply::Moved(to) if hops < 5 => {
                    let next = url.join(&to)?;
                    let mut s = self.lock();
                    if s.url == url {
                        s.url = next;
                    }
                    hops += 1;
                }
                Reply::Moved(_) => return Err(Error::Http("too many redirects".into())),
            }
        }
    }

    pub(super) fn renew(&self, failed: &Url) -> bool {
        let (renew, headers) = {
            let mut s = self.lock();
            if s.url != *failed {
                return true;
            }
            let Some(renew) = s.renew.clone() else {
                return false;
            };
            if s.cancelled || s.renewed_at.is_some_and(|t| t.elapsed() < RENEW_EVERY) {
                return false;
            }
            s.renewed_at = Some(Instant::now());
            (renew, s.headers.clone())
        };
        let fresh = (renew.0)().and_then(|link| self.locate(&link, &headers));
        let mut s = self.lock();
        match fresh {
            Ok(url) => {
                s.asked = url.clone();
                s.url = url;
                s.refused = None;
                s.stats.reconnects += 1;
                s.record_upstream("upstream_reconnect", "reason=renew".into());
                true
            }
            Err(e) => {
                s.error = Some(format!("renewing the link: {e}"));
                false
            }
        }
    }

    fn locate(&self, link: &str, headers: &[(String, String)]) -> Result<Url> {
        let mut url = Url::parse(link)?;
        for _ in 0..5 {
            let reply = Request {
                url: &url,
                headers,
                from: 0,
                to: Some(0),
                connect_timeout: self.opts.connect_timeout,
                read_timeout: self.opts.read_timeout,
            }
            .exchange(|_| {})?;
            match reply {
                Reply::Body(mut r) => {
                    if r.total != Some(self.len) {
                        return Err(Error::Refused("the new link is to another file".into()));
                    }
                    let mut b = [0u8; 1];
                    let _ = r.read_into(&mut b);
                    return Ok(url);
                }
                Reply::Moved(to) => url = url.join(&to)?,
            }
        }
        Err(Error::Http("too many redirects".into()))
    }

    pub(super) fn fetch_chunks(&self, idx: u64, n: u64, who: &Who) -> Result<Vec<Arc<Vec<u8>>>> {
        let from = idx * self.cs;
        let to = ((idx + n) * self.cs).min(self.len) - 1;
        let mut v = vec![0u8; (to - from + 1) as usize];
        let mut got = 0usize;
        let mut retry = Retry::start();
        let id = {
            let mut s = self.lock();
            s.next_id += 1;
            s.next_id
        };
        let gone = |s: &St| s.cancelled || who.gone();
        let result = loop {
            if got == v.len() {
                break Ok(());
            }
            let silence = match retry.n {
                0 => self.opts.read_timeout.min(SHORT_FIRST_TRY),
                _ => self.opts.read_timeout,
            };
            let res = self
                .request(from + got as u64, Some(to), silence, |sock| {
                    let mut s = self.lock();
                    match sock.try_clone() {
                        Ok(c) if !gone(&s) => {
                            s.direct.insert(id, (who.id, c));
                        }
                        _ => abort(sock),
                    }
                })
                .map(|(url, mut r)| (url, self.read_counted(&mut r, &mut v[got..], idx, n)));
            self.lock().direct.remove(&id);
            let (url, failed) = match res {
                Ok((url, (k, r))) => {
                    got += k;
                    if k > 0 {
                        retry = Retry::start();
                    }
                    let failed = match r {
                        Err(e) => Some(e),
                        Ok(()) if got < v.len() => Some(Error::Http("short range response".into())),
                        Ok(()) => None,
                    };
                    (Some(url), failed)
                }
                Err(e) => (None, Some(e)),
            };
            let url = url.unwrap_or_else(|| self.lock().url.clone());
            let renewed =
                got < v.len() && matches!(failed, Some(Error::Refused(_))) && self.renew(&url);
            let mut s = self.lock();
            if gone(&s) {
                break Err(Error::Cancelled);
            }
            match failed {
                None => {}
                Some(_) if got == v.len() || renewed => {}
                Some(e) => match retry.after(&e) {
                    Some(wait) => {
                        s.error = Some(e.to_string());
                        let until = Instant::now() + wait;
                        while !gone(&s) {
                            let left = until.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            s = self
                                .data
                                .wait_timeout(s, left)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                    None => break Err(e),
                },
            }
        };
        result?;
        if n == 1 {
            Ok(vec![Arc::new(v)])
        } else {
            Ok(v.chunks(self.cs as usize)
                .map(|c| Arc::new(c.to_vec()))
                .collect())
        }
    }

    fn read_counted(
        &self,
        r: &mut Response,
        buf: &mut [u8],
        idx: u64,
        n: u64,
    ) -> (usize, Result<()>) {
        let mut got = 0;
        while got < buf.len() {
            let end = (got + PROGRESS_STEP).min(buf.len());
            let (k, res) = r.read_into(&mut buf[got..end]);
            got += k;
            if k > 0 {
                let mut s = self.lock();
                s.stats.bytes_in += k as u64;
                s.stats.net_bytes += k as u64;
                s.short_bytes += k as u64;
                for i in idx..idx + n {
                    if let Some(p) = s.inflight.get_mut(&i) {
                        *p += k as u64;
                    }
                }
                drop(s);
                self.data.notify_all();
            }
            if res.is_err() || got < end {
                return (got, res);
            }
        }
        (got, Ok(()))
    }
}
