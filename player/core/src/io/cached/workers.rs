//! Background worker threads for a cached file: sequential stream, prefetcher, and disk writer.

use super::manager::Room;
use super::{
    Ask, Core, ReadTier, Who, CHECKPOINT_CHUNKS, CHECKPOINT_EVERY, MAX_RECOVERY_RANGE, NO_CHUNK,
    PLAYBACK_SILENCE, PREFETCH_QUEUE, PROGRESS_STEP, READ_THROUGH_CHUNKS, RECOVERY_RANGE,
    STREAM_SILENCE, STREAM_STEP,
};
use crate::error::{Error, Result};
use crate::io::http::{abort, Response};
use crate::io::sparse::ChunkTier;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

impl Core {
    /// Starts the writer thread (none without a data file).
    pub(super) fn start_writer(self: &Arc<Self>) {
        if self.data_file.is_none() {
            return;
        }
        let w = self.clone();
        let started = thread::Builder::new()
            .name("cp-cache-write".into())
            .spawn(move || w.writer())
            .is_ok();
        if !started {
            let mut s = self.lock();
            s.writer_gone = true;
            self.degrade(&mut s, "could not start the disk writer");
            let closing = s.closing;
            drop(s);
            if closing {
                if let Some(m) = self.mgr.upgrade() {
                    m.retire(self);
                }
            }
        }
    }

    /// The stream thread: keeps one response flowing into memory, ahead of playback.
    pub(super) fn stream(self: Arc<Self>) {
        let mut failures = 0u32;
        let mut seen = u64::MAX;
        let mut ask = Ask::Open;
        let mut struck = false;
        loop {
            let (gen, from, playback) = {
                let mut s = self.lock();
                loop {
                    if s.cancelled {
                        s.stream_alive = false;
                        return;
                    }
                    if s.gen != seen {
                        seen = s.gen;
                        failures = 0;
                    }
                    if s.filling.is_none() && s.stream_at.is_multiple_of(self.cs) {
                        let mut k = s.stream_at / self.cs;
                        while k < self.nchunks && self.has_chunk(&s, k) {
                            k += 1;
                        }
                        s.stream_at = (k * self.cs).min(self.len);
                    }
                    let ahead_ok = s.stream_at < s.read_pos + self.ahead(&s);
                    if s.stream_at < self.len && ahead_ok {
                        break;
                    }
                    s = self
                        .wake
                        .wait_timeout(s, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                (
                    s.gen,
                    s.stream_at,
                    matches!(s.owner, Some((_, ReadTier::Playback))),
                )
            };
            let (to, silence) = match ask {
                Ask::Open if playback => (None, PLAYBACK_SILENCE),
                Ask::Open => (None, STREAM_SILENCE),
                Ask::Ranges { size, .. } => (
                    Some(from.saturating_add(size).min(self.len) - 1),
                    STREAM_SILENCE,
                ),
            };
            let resp = self.request(from, to, self.opts.read_timeout.min(silence), |sock| {
                let mut s = self.lock();
                match sock.try_clone() {
                    Ok(c) if s.gen == gen && !s.cancelled => s.stream_sock = Some(c),
                    _ => abort(sock),
                }
            });
            let (url, result) = match resp {
                Ok((url, r)) => (Some(url), self.drain(r, gen)),
                Err(e) => (None, Err(e)),
            };
            let mut s = self.lock();
            if s.cancelled {
                s.stream_alive = false;
                return;
            }
            if s.gen != gen {
                continue;
            }
            match result {
                Ok(()) => {
                    failures = 0;
                    if s.stream_at > from {
                        ask = match ask {
                            Ask::Ranges { size, confirmed }
                                if confirmed || size < MAX_RECOVERY_RANGE =>
                            {
                                Ask::Ranges {
                                    size: (size * 2).min(MAX_RECOVERY_RANGE),
                                    confirmed,
                                }
                            }
                            Ask::Ranges { .. } => Ask::Open,
                            Ask::Open => {
                                struck = false;
                                Ask::Open
                            }
                        };
                    }
                }
                Err(Error::Refused(m)) => {
                    let url = url.unwrap_or_else(|| s.url.clone());
                    drop(s);
                    if self.renew(&url) {
                        continue;
                    }
                    s = self.lock();
                    s.refused = Some(m);
                    s.stream_alive = false;
                    self.data.notify_all();
                    return;
                }
                Err(e) if !e.is_transient() && !matches!(e, Error::Cancelled) => {
                    s.error = Some(e.to_string());
                    s.stream_error = Some((gen, e));
                    s.stream_alive = false;
                    self.data.notify_all();
                    return;
                }
                Err(e) => {
                    if s.stream_at > from {
                        failures = 0;
                    }
                    failures += 1;
                    s.stats.reconnects += 1;
                    s.error = Some(e.to_string());
                    self.data.notify_all();
                    let silent = matches!(&e, Error::Io(err) if matches!(err.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock));
                    if silent {
                        if let Some(u) = s.stats.upstream.as_mut() {
                            u.timeouts += 1;
                        }
                        s.record_upstream(
                            "upstream_timeout",
                            format!("from={from} failures={failures}"),
                        );
                    } else {
                        s.record_upstream(
                            "upstream_reconnect",
                            format!("kind={} from={from} failures={failures}", e.kind()),
                        );
                    }
                    if silent && playback && ask == Ask::Open {
                        let range_size = if struck {
                            MAX_RECOVERY_RANGE
                        } else {
                            RECOVERY_RANGE
                        };
                        ask = Ask::Ranges {
                            size: range_size,
                            confirmed: struck,
                        };
                        struck = true;
                        if let Some(u) = s.stats.upstream.as_mut() {
                            u.fallbacks += 1;
                        }
                        s.record_upstream(
                            "upstream_fallback",
                            format!("range_bytes={range_size} from={from}"),
                        );
                        if failures == 1 {
                            continue;
                        }
                    }
                    let wait = Duration::from_millis((100u64 << failures.min(5)).min(3000));
                    let until = Instant::now() + wait;
                    while s.gen == gen && !s.cancelled {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        s = self
                            .wake
                            .wait_timeout(s, left)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            }
        }
    }

    fn drain(&self, mut r: Response, gen: u64) -> Result<()> {
        {
            let mut s = self.lock();
            if s.gen != gen {
                return Ok(());
            }
            s.stream_sock = r.aborter().ok();
            s.error = None;
        }
        let cs = self.cs;
        let mut scratch = vec![0u8; STREAM_STEP];
        loop {
            let at = r.start + (r.length - r.remaining());
            if r.remaining() == 0 || at >= self.len {
                return Ok(());
            }
            let k = at / cs;
            let first = k * cs;
            let end = (first + cs).min(self.len);
            let chunk_len = (end - first) as usize;
            let mut filled = {
                let mut s = self.lock();
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if at == first {
                    let mut m = k;
                    while m < self.nchunks && self.has_chunk(&s, m) {
                        m += 1;
                    }
                    if m - k > READ_THROUGH_CHUNKS {
                        s.stream_at = (m * cs).min(self.len);
                        s.stream_sock = None;
                        return Ok(());
                    }
                    s.filling = Some((k, Vec::with_capacity(chunk_len)));
                    s.filling_tier = ChunkTier::ReadAhead;
                    0usize
                } else {
                    let resumed = match &s.filling {
                        Some((f, v)) if *f == k && first + v.len() as u64 == at => Some(v.len()),
                        _ => None,
                    };
                    match resumed {
                        Some(len) => len,
                        None => {
                            s.stream_at = first;
                            s.filling = None;
                            return Err(Error::Http("stream lost its place".into()));
                        }
                    }
                }
            };
            let res = loop {
                let left = chunk_len.saturating_sub(filled);
                if left == 0 {
                    break Ok(());
                }
                let waiting = self.data_waiters.load(Ordering::Relaxed) > 0;
                let step = left.min(if waiting { PROGRESS_STEP } else { STREAM_STEP });
                let (n, res) = r.read_into(&mut scratch[..step]);
                filled += n;
                {
                    let mut s = self.lock();
                    if s.gen != gen || s.cancelled {
                        return Ok(());
                    }
                    if let Some((_, v)) = s.filling.as_mut() {
                        v.extend_from_slice(&scratch[..n]);
                    }
                    s.stream_at += n as u64;
                    s.stream_bytes += n as u64;
                    s.stats.bytes_in += n as u64;
                    s.stats.net_bytes += n as u64;
                    s.rate_bytes += n as u64;
                    if filled == chunk_len {
                        if let Some((_, v)) = s.filling.take() {
                            let tier = s.filling_tier;
                            self.insert(&mut s, k, Arc::new(v), tier);
                        }
                    }
                }
                if self.data_waiters.load(Ordering::Relaxed) > 0 {
                    self.data.notify_all();
                }
                if res.is_err() || n < step {
                    break res;
                }
            };
            let mut s = self.lock();
            if s.gen != gen || s.cancelled {
                return Ok(());
            }
            let dt = s.rate_at.elapsed();
            if dt >= Duration::from_millis(500) {
                let inst = (s.rate_bytes as f64 / dt.as_secs_f64()) as u64;
                s.stats.rate = if s.stats.rate == 0 {
                    inst
                } else {
                    (s.stats.rate * 3 + inst) / 4
                };
                s.speed = s.stats.rate;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
            if self.data_waiters.load(Ordering::Relaxed) > 0 {
                self.data.notify_all();
            }
            res?;
            let ring_cap = (self.cfg.mem_ring_bytes as u64).max(cs * 4);
            let bp_since = Instant::now();
            while !s.disk_degraded
                && s.stream_at >= s.read_pos.saturating_add(ring_cap / 2)
                && (s.dirty.len() as u64).saturating_mul(cs) >= ring_cap
            {
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if bp_since.elapsed() > Duration::from_secs(30) {
                    s.stream_sock = None;
                    return Ok(());
                }
                s = self
                    .data
                    .wait_timeout(s, Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
            let since = Instant::now();
            while s.stream_at >= s.read_pos.saturating_add(self.ahead(&s)) {
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if (s.owner.is_none() && s.resting_prewarm.is_none())
                    || since.elapsed() > Duration::from_secs(30)
                {
                    s.stream_sock = None;
                    return Ok(());
                }
                s.stats.rate = 0;
                s = self
                    .wake
                    .wait_timeout(s, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
        }
    }

    pub(super) fn drop_landing(&self) -> u64 {
        let mut s = self.lock();
        s.landing_gen += 1;
        s.prefetch.retain(|&(_, _, landing)| landing == 0);
        s.landing_gen
    }

    pub(super) fn prefetch(self: &Arc<Self>, offset: u64, len: u64, landing: u64) {
        if len == 0 || offset >= self.len {
            return;
        }
        let mut s = self.lock();
        if s.cancelled {
            return;
        }
        if s.prefetch.len() >= PREFETCH_QUEUE {
            s.prefetch.pop_front();
        }
        s.prefetch
            .push_back((offset, len.min(self.len - offset), landing));
        if !s.prefetcher_alive {
            let me = self.clone();
            if thread::Builder::new()
                .name("cp-cache-prefetch".into())
                .spawn(move || me.prefetcher())
                .is_ok()
            {
                s.prefetcher_alive = true;
            }
        }
        self.work.notify_all();
    }

    fn prefetcher(self: Arc<Self>) {
        let never = AtomicBool::new(false);
        let no_chunk = AtomicU64::new(NO_CHUNK);
        loop {
            let (off, len, landing) = {
                let mut s = self.lock();
                loop {
                    if s.cancelled {
                        s.prefetcher_alive = false;
                        return;
                    }
                    if let Some(r) = s.prefetch.pop_front() {
                        break r;
                    }
                    s = self
                        .work
                        .wait_timeout(s, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            };
            let end = off + len;
            let last = (end - 1) / self.cs;
            let mut k = off / self.cs;
            while k <= last {
                let mut s = self.lock();
                while !s.cancelled && (s.short_busy || s.short_waiters > 0) {
                    s = self
                        .data
                        .wait_timeout(s, Duration::from_millis(100))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                if s.cancelled {
                    s.prefetcher_alive = false;
                    return;
                }
                if landing != 0 && landing != s.landing_gen {
                    break;
                }
                if self.has_chunk(&s, k) {
                    self.promote(&mut s, k, ChunkTier::Prefetch);
                    k += 1;
                    continue;
                }
                if s.inflight.contains_key(&k) || self.stream_reaches(&s, k * self.cs, self.cs * 2)
                {
                    k += 1;
                    continue;
                }
                let n =
                    if k < last && !self.has_chunk(&s, k + 1) && !s.inflight.contains_key(&(k + 1))
                    {
                        2
                    } else {
                        1
                    };
                s.short_busy = true;
                s.short_by_prefetch = true;
                for i in k..k + n {
                    s.inflight.insert(i, 0);
                }
                drop(s);
                let who = Who {
                    id: 0,
                    tier: ReadTier::Prefetch,
                    cancelled: &never,
                    interrupts: &self.prefetch_yield,
                    since: self.prefetch_yield.load(Ordering::Acquire),
                    last_direct: &no_chunk,
                };
                let got = self.fetch_chunks(k, n, &who);
                let mut s = self.lock();
                s.short_busy = false;
                s.short_by_prefetch = false;
                for i in k..k + n {
                    s.inflight.remove(&i);
                }
                self.data.notify_all();
                match got {
                    Ok(blocks) => {
                        for (i, b) in blocks.into_iter().enumerate() {
                            self.insert(&mut s, k + i as u64, b, ChunkTier::Prefetch);
                        }
                    }
                    Err(Error::Cancelled) if !s.cancelled => {
                        let at = k * self.cs;
                        if s.prefetch.len() >= PREFETCH_QUEUE {
                            s.prefetch.pop_back();
                        }
                        s.prefetch.push_front((at, end - at, landing));
                        break;
                    }
                    Err(_) => break,
                }
                k += n;
            }
        }
    }

    fn writer(self: Arc<Self>) {
        enum Job {
            Write(u64, Arc<Vec<u8>>, ChunkTier),
            Checkpoint(u64),
            Exit,
        }
        let mut unsynced = 0u32;
        let mut last = Instant::now();
        loop {
            let job = {
                let mut s = self.lock();
                loop {
                    let due = (unsynced > 0 || s.tiers_changed)
                        && (unsynced >= CHECKPOINT_CHUNKS
                            || last.elapsed() >= CHECKPOINT_EVERY
                            || s.flush_req > s.flushed
                            || s.closing);
                    if due
                        && !s.disk_degraded
                        && (unsynced >= CHECKPOINT_CHUNKS || s.dirty.is_empty())
                    {
                        let mark = if s.dirty.is_empty() {
                            s.flush_req
                        } else {
                            s.flushed
                        };
                        break Job::Checkpoint(mark);
                    }
                    if let Some(idx) = s.dirty.pop_front() {
                        match s.mem.get(&idx) {
                            Some(b) if b.dirty => break Job::Write(idx, b.data.clone(), b.tier),
                            _ => continue,
                        }
                    }
                    if s.flush_req > s.flushed {
                        s.flushed = s.flush_req;
                        self.data.notify_all();
                        continue;
                    }
                    if s.closing {
                        s.writer_gone = true;
                        s.mem.clear();
                        s.mem_used = 0;
                        break Job::Exit;
                    }
                    s = self
                        .work
                        .wait_timeout(s, Duration::from_millis(500))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            };
            match job {
                Job::Exit => break,
                Job::Checkpoint(mark) => {
                    let states = {
                        let mut s = self.lock();
                        s.tiers_changed = false;
                        s.disk_map.clone()
                    };
                    let r = {
                        let mut d = self.disk();
                        match d.as_mut() {
                            Some(f) => {
                                for (i, &t) in states.iter().enumerate() {
                                    if let Some(t) = ChunkTier::from_u8(t) {
                                        f.set_tier(i as u64, t);
                                    }
                                }
                                f.checkpoint()
                            }
                            None => Ok(()),
                        }
                    };
                    unsynced = 0;
                    last = Instant::now();
                    let mut s = self.lock();
                    match r {
                        Ok(()) => {
                            s.flushed = s.flushed.max(mark);
                            self.data.notify_all();
                        }
                        Err(e) => self.degrade(&mut s, &e.to_string()),
                    }
                }
                Job::Write(idx, data, tier) => {
                    let room = match self.mgr.upgrade() {
                        Some(m) => m.reserve(data.len() as u64),
                        None => Room::Full,
                    };
                    let full = matches!(room, Room::Full);
                    let r = match room {
                        Room::Ok => self.write_chunk(idx, &data, tier),
                        Room::Full => Ok(false),
                        Room::Floor => Err(std::io::Error::other("the disk is nearly full")),
                    };
                    let mut s = self.lock();
                    s.disk_full = full;
                    match r {
                        Ok(written) => {
                            if let Some(b) = s.mem.get_mut(&idx) {
                                b.dirty = false;
                            }
                            if written {
                                unsynced += 1;
                                let tier = s.mem.get(&idx).map_or(tier, |b| b.tier.best(tier));
                                if s.disk_map[idx as usize] == 0 {
                                    s.disk_chunks += 1;
                                    s.disk_bytes += data.len() as u64;
                                }
                                s.disk_map[idx as usize] = tier as u8;
                            }
                        }
                        Err(e) => self.degrade(&mut s, &e.to_string()),
                    }
                    self.data.notify_all();
                }
            }
        }
        self.data.notify_all();
        if let Some(m) = self.mgr.upgrade() {
            m.retire(&self);
        }
    }

    fn write_chunk(&self, idx: u64, data: &[u8], tier: ChunkTier) -> std::io::Result<bool> {
        #[cfg(test)]
        if self.fail_writes.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("injected write failure"));
        }
        let mut d = self.disk();
        let Some(f) = d.as_mut() else {
            return Ok(false);
        };
        if f.is_present(idx) {
            return Ok(false);
        }
        f.write_chunk(idx, data, tier)?;
        drop(d);
        self.charged.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(true)
    }
}
