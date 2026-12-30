//! The server's side of a playing: one connection that sends a film, or a run of HTTP
//! requests for one. It is written to when something happens, never for each packet.

use super::add;
use super::plays::short;
use shared::bytes::{ByteSource, SourceStats, UpstreamStats};
use shared::json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;
use streaming::Coverage;

const MAX_EVENTS: usize = 1000;

/// How the sending began.
#[derive(Clone, Default)]
pub struct Start {
    /// `local_core`, `cloud_core` or `http`.
    pub kind: &'static str,
    pub session: u64,
    /// Counts the film's own bytes as they are sent.
    pub media_bytes: Option<Arc<AtomicU64>>,
    /// From being asked to having told what is in the film.
    pub open_ms: u64,
    /// Whether the film's index was ready (`forked`) or had to be read (`cold`).
    pub warmth: &'static str,
    /// The rest is for films from TorBox. Whether the film store keeps it:
    pub cached: Option<bool>,
    /// How long opening it at TorBox took.
    pub source_ms: Option<u64>,
    pub upstream: Option<Upstream>,
    /// What was stored of it already.
    pub cache_before: Option<Coverage>,
}

/// The film as `streaming` brings it. Several may read it at once, so what one sending had of
/// it is the difference from when it began.
#[derive(Clone)]
pub struct Upstream {
    source: Weak<dyn ByteSource>,
    before: SourceStats,
    /// The last line taken over from the film's own Journal.
    read_to: u64,
}

impl Upstream {
    /// None for a film on this server's own disk.
    pub fn of(source: &Arc<dyn ByteSource>) -> Option<Upstream> {
        let before = source.stats();
        before.upstream.map(|_| Upstream {
            source: Arc::downgrade(source),
            before,
            read_to: source.upstream_events(u64::MAX).1,
        })
    }
}

pub struct Sending {
    pub conn: u64,
    pub device: Option<String>,
    pub path: String,
    /// The playing it is for, as the app calls it.
    pub attempt: Option<String>,
    pub opened: Instant,
    opened_unix_ms: i64,
    /// None until the film is open.
    pub start: Option<Start>,
    pub seeks: u64,
    pub scrubs: u64,
    /// When it closed, and how: `ok` when the player left, else what went wrong.
    pub closed: Option<(Instant, String)>,
    /// For HTTP: how many requests, how many of them are being answered now, and the bytes
    /// they asked for. A player may hang up before it has them all.
    pub requests: u64,
    pub active: u64,
    pub bytes_asked: u64,
    /// The source's figures and the film store's, as the sending let them go.
    pub upstream_after: Option<SourceStats>,
    pub cache_after: Option<Coverage>,
    /// Milliseconds since `opened`, what, and more about it.
    events: VecDeque<(u64, &'static str, String)>,
    dropped_events: u64,
}

impl Sending {
    pub fn new(conn: u64, device: Option<String>, path: String, attempt: Option<String>) -> Self {
        Sending {
            conn,
            device,
            path,
            attempt,
            opened: Instant::now(),
            opened_unix_ms: super::plays::unix_now_ms(),
            start: None,
            seeks: 0,
            scrubs: 0,
            closed: None,
            requests: 0,
            active: 0,
            bytes_asked: 0,
            upstream_after: None,
            cache_after: None,
            events: VecDeque::new(),
            dropped_events: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.closed.is_none()
    }

    /// Notes that something happens now, after what the film's own Journal has said since.
    pub fn note(&mut self, kind: &'static str, detail: &str) {
        self.catch_up();
        self.push(Instant::now(), kind, detail);
    }

    fn push(&mut self, at: Instant, kind: &'static str, detail: &str) {
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
            self.dropped_events += 1;
        }
        let ms = at.saturating_duration_since(self.opened).as_millis() as u64;
        self.events.push_back((ms, kind, short(detail, 200)));
    }

    /// Takes over the new lines of the film's own Journal.
    pub fn catch_up(&mut self) {
        let up = self.start.as_mut().and_then(|s| s.upstream.as_mut());
        let Some((up, source)) = up.and_then(|up| up.source.upgrade().map(|s| (up, s))) else {
            return;
        };
        let (events, read_to, missed) = source.upstream_events(up.read_to);
        up.read_to = read_to;
        self.dropped_events += missed;
        for e in events {
            self.push(e.at, e.kind, &e.detail);
        }
    }

    /// What the source did since this sending began, up to now or to when it let go.
    pub fn upstream(&self) -> Option<SourceStats> {
        let up = self.start.as_ref()?.upstream.as_ref()?;
        let now = match self.upstream_after {
            Some(after) => after,
            None => up.source.upgrade()?.stats(),
        };
        let (was, is) = (up.before.upstream?, now.upstream?);
        Some(SourceStats {
            disk_bytes: now.disk_bytes.saturating_sub(up.before.disk_bytes),
            mem_bytes: now.mem_bytes.saturating_sub(up.before.mem_bytes),
            net_bytes: now.net_bytes.saturating_sub(up.before.net_bytes),
            reconnects: now.reconnects.saturating_sub(up.before.reconnects),
            upstream: Some(UpstreamStats {
                answered: is.answered.saturating_sub(was.answered),
                first_byte_ms_total: is
                    .first_byte_ms_total
                    .saturating_sub(was.first_byte_ms_total),
                timeouts: is.timeouts.saturating_sub(was.timeouts),
                fallbacks: is.fallbacks.saturating_sub(was.fallbacks),
                ..is
            }),
            ..SourceStats::default()
        })
    }

    pub fn to_json(&self, now: Instant) -> Value {
        let n = |n: u64| n as i64;
        let mut o = Value::obj();
        o.push("conn", n(self.conn));
        add(&mut o, "device", self.device.as_deref());
        add(&mut o, "attempt_id", self.attempt.as_deref());
        o.push("path", self.path.as_str());
        o.push("opened_s_ago", n((now - self.opened).as_secs()));
        o.push("opened_unix_ms", self.opened_unix_ms);
        match &self.start {
            Some(s) => self.say_start(&mut o, s),
            None => o.push("kind", "not_started"),
        }
        o.push("seeks", n(self.seeks));
        o.push("scrubs", n(self.scrubs));
        if !self.events.is_empty() {
            let mut events: Vec<_> = self.events.iter().collect();
            events.sort_by_key(|e| e.0);
            let events = events.into_iter().map(|(ms, kind, detail)| {
                Value::Arr(vec![n(*ms).into(), (*kind).into(), detail.as_str().into()])
            });
            o.push("events", Value::Arr(events.collect()));
        }
        if self.dropped_events > 0 {
            o.push("dropped_events", n(self.dropped_events));
        }
        o.push("open", self.is_open());
        let until = self.closed.as_ref().map_or(now, |(at, _)| *at);
        o.push("secs", n((until - self.opened).as_secs()));
        add(&mut o, "end", self.closed.as_ref().map(|(_, how)| &**how));
        o
    }

    fn say_start(&self, o: &mut Value, s: &Start) {
        let n = |n: u64| n as i64;
        o.push("kind", s.kind);
        o.push("session_id", n(s.session));
        o.push("open_ms", n(s.open_ms));
        o.push("warmth", s.warmth);
        add(o, "cached", s.cached);
        add(o, "source_ms", s.source_ms.map(n));
        add(o, "cache_before", s.cache_before.map(coverage));
        add(o, "cache_after", self.cache_after.map(coverage));
        if let Some(up) = self.upstream() {
            o.push("disk_bytes", n(up.disk_bytes));
            o.push("mem_bytes", n(up.mem_bytes));
            o.push("net_bytes", n(up.net_bytes));
            o.push("upstream", upstream(&up));
        }
        if s.kind == "http" {
            o.push("requests", n(self.requests));
            o.push("bytes_asked", n(self.bytes_asked));
        } else {
            let sent = s.media_bytes.as_ref();
            let sent = sent.map_or(0, |m| m.load(Ordering::Relaxed));
            o.push("media_bytes_sent", n(sent));
        }
    }
}

fn upstream(s: &SourceStats) -> Value {
    let up = s.upstream.unwrap_or_default();
    let answered = up.answered > 0;
    let mean = |()| (up.first_byte_ms_total / u64::from(up.answered)) as i64;
    let mut o = Value::obj();
    o.push("requests", i64::from(up.answered));
    add(&mut o, "first_byte_ms", answered.then_some(()).map(mean));
    let last = i64::from(up.first_byte_ms_last);
    add(&mut o, "first_byte_last_ms", answered.then_some(last));
    let speed = i64::from(up.connection_mbps_last);
    add(&mut o, "connection_mbps", (speed > 0).then_some(speed));
    o.push("timeouts", i64::from(up.timeouts));
    o.push("fallbacks", i64::from(up.fallbacks));
    o.push("reconnects", i64::from(s.reconnects));
    o
}

fn coverage(c: Coverage) -> Value {
    let mut o = Value::obj();
    o.push("cached_bytes", c.cached_bytes as i64);
    o.push("total_bytes", c.total_bytes as i64);
    if c.total_bytes > 0 {
        let part = c.cached_bytes as f64 / c.total_bytes as f64;
        o.push("pct", (part * 1000.0).round() / 10.0);
    }
    o.push("mem_bytes", c.mem_bytes as i64);
    o.push("disk_degraded", c.disk_degraded);
    o
}
