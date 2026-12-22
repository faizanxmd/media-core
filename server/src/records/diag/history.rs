//! Independent snapshots let a connection outlive the engine even if its app never
//! reports. Only the live matcher decides ownership. Database reads never infer a
//! match from two similar paths or from connection numbers reused after a restart.

use super::*;
use crate::records::telemetry::Telemetry;
use std::collections::{HashMap, HashSet};

pub(super) struct History {
    pub(super) store: Arc<Telemetry>,
    boot: String,
}

pub(crate) struct Snapshot {
    pub id: String,
    pub saved: i64,
    pub owner: Option<String>,
    pub data: Value,
}

fn attempt_key(a: &Attempt) -> String {
    let device = crate::library::catalog::path_id(a.device.as_deref().unwrap_or_default());
    format!("a:{device}:{}", a.id)
}

impl Snapshot {
    pub(super) fn attempt(a: &Attempt, now: Instant) -> Self {
        let mut o = Value::obj();
        o.push("attempt", a.id.as_str());
        if let Some(d) = &a.device {
            o.push("device", d.as_str());
        }
        o.push("platform", a.platform.as_str());
        o.push("app_version", a.app_version.as_str());
        o.push("path", a.path.as_str());
        o.push("began_s_ago", now.duration_since(a.began).as_secs() as i64);
        o.push("began_unix_ms", a.began_unix_ms);
        o.push("heard_s_ago", now.duration_since(a.heard).as_secs() as i64);
        o.push("reports", a.reports as i64);
        o.push("client", a.report.clone());
        Self {
            id: attempt_key(a),
            saved: crate::unix_now(),
            owner: None,
            data: o,
        }
    }

    fn save(mut self, store: &Telemetry) {
        // Retain the opaque library id for troubleshooting, never a filename, URL,
        // device id or a profile's language choices.
        let o = &mut self.data;
        o.remove("device");
        let path = o.s("path");
        let item = path.strip_prefix("api/v1/stream/").unwrap_or(path);
        if crate::app::is_item_id(item.strip_prefix("cloud_").unwrap_or(item)) {
            let item = item.to_string();
            o.set("path", item);
        } else {
            o.remove("path");
        }
        o.push("engine_build", crate::records::telemetry::engine_build());
        if let Some(mut client) = o.get("client").cloned() {
            let events: Vec<_> = client
                .get("events")
                .map(Value::arr)
                .unwrap_or_default()
                .iter()
                .filter(|event| {
                    !event
                        .arr()
                        .get(1)
                        .and_then(Value::str)
                        .is_some_and(|kind| kind.starts_with("choice_"))
                })
                .cloned()
                .collect();
            client.set("events", events);
            o.set("client", client);
        }
        redact(o);
        store.snapshot(self);
    }

    fn restore(&mut self, now: i64) {
        let o = &mut self.data;
        o.push("archived", true);
        o.push("saved_at", self.saved);
        let age = (now - self.saved).max(0);
        for key in ["began_s_ago", "heard_s_ago", "opened_s_ago"] {
            if let Some(n) = o.get(key).and_then(Value::num) {
                o.set(key, n + age as f64);
            }
        }
        if o.get("open").and_then(Value::bool) == Some(true) {
            o.set("open", false);
            o.set("end", "unfinished");
        }
        if let Some(mut c) = o.get("client").cloned() {
            if running(c.s("outcome")) {
                c.set("outcome", "unfinished");
                c.set("playing", false);
                o.set("client", c);
            }
        }
    }
}

// Errors and event text can include a remote link or a filesystem path.
fn redact(v: &mut Value) {
    match v {
        Value::Str(s) if looks_like_link_or_path(s) => {
            *s = "[redacted]".into();
        }
        Value::Arr(a) => a.iter_mut().for_each(redact),
        Value::Obj(o) => o.iter_mut().for_each(|(_, v)| redact(v)),
        _ => {}
    }
}

/// A link, a query string, a Windows path, or a `/` that isn't just a ratio of two numbers
/// (the engine's cache figures read `cov=611717760/48904671872` and must survive).
fn looks_like_link_or_path(s: &str) -> bool {
    if s.contains("://") || s.contains('\\') || s.contains('?') {
        return true;
    }
    let b = s.as_bytes();
    b.iter().enumerate().any(|(i, &c)| {
        c == b'/'
            && !(i > 0 && b[i - 1].is_ascii_digit() && b.get(i + 1).is_some_and(u8::is_ascii_digit))
    })
}

impl Diag {
    pub(crate) fn with_history(store: Arc<Telemetry>) -> Self {
        Self {
            history: store.enabled().then(|| History {
                store,
                boot: crate::doors::auth::rand_hex(12),
            }),
            ..Self::default()
        }
    }

    fn recording(&self) -> Option<&History> {
        self.history
            .as_ref()
            .filter(|h| h.store.keeping_diagnostics())
    }

    fn engine_key(&self, conn: u64) -> String {
        let boot = self.history.as_ref().map_or("", |h| h.boot.as_str());
        format!("e:{boot}:{conn}")
    }

    pub(super) fn engine_snapshot(
        &self,
        g: &Inner,
        e: &EngineRec,
        owner: Owner,
        now: Instant,
    ) -> Snapshot {
        let mut data = engine_json(e, now);
        let owner = match owner {
            Owner::Attempt(i) => Some(attempt_key(&g.attempts[i])),
            Owner::Ambiguous => {
                data.push("ambiguous", true);
                None
            }
            Owner::None => None,
        };
        Snapshot {
            id: self.engine_key(e.conn),
            saved: crate::unix_now(),
            owner,
            data,
        }
    }

    pub(super) fn save_engine(&self, g: &Inner, conn: u64) {
        let Some(h) = self.recording() else { return };
        if let Some(e) = g.engine.iter().rev().find(|e| e.conn == conn) {
            self.engine_snapshot(g, e, owner_of(g, e), Instant::now())
                .save(&h.store);
        }
    }

    pub(super) fn save_attempt(&self, g: &Inner, i: usize) {
        let Some(h) = self.recording() else { return };
        let a = &g.attempts[i];
        Snapshot::attempt(a, Instant::now()).save(&h.store);
        for e in g.engine.iter().filter(|e| could_own(a, e)) {
            let owner = match owner_of(g, e) {
                Owner::Attempt(idx) => Some(attempt_key(&g.attempts[idx])),
                _ => None,
            };
            h.store.link(self.engine_key(e.conn), owner);
        }
    }

    pub(crate) fn clear_recent(&self) {
        let mut g = self.lock();
        g.engine.retain(|e| e.closed.is_none());
        g.attempts
            .retain(|a| running(a.report.s("outcome")) && a.heard.elapsed() < LIVE_FOR);
    }

    // Capture byte counters even for older clients that never send a heartbeat.
    pub(crate) fn checkpoint(&self) {
        let Some(h) = self.recording() else { return };
        let mut g = self.lock();
        if g.checkpoint
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15))
        {
            return;
        }
        let now = Instant::now();
        g.checkpoint = Some(now);
        for e in g.engine.iter_mut().filter(|e| e.closed.is_none()) {
            e.drain_upstream();
        }
        for e in g.engine.iter().filter(|e| e.closed.is_none()) {
            self.engine_snapshot(&g, e, owner_of(&g, e), now)
                .save(&h.store);
        }
    }
}

pub(super) fn combine(
    mut attempts: Vec<Snapshot>,
    mut engine: Vec<Snapshot>,
    history: Vec<Snapshot>,
) -> Value {
    let current: HashSet<_> = attempts
        .iter()
        .chain(&engine)
        .map(|r| r.id.clone())
        .collect();
    let now = crate::unix_now();
    for mut row in history {
        if current.contains(&row.id) {
            continue;
        }
        row.restore(now);
        if row.id.starts_with("a:") {
            attempts.push(row);
        } else {
            engine.push(row);
        }
    }
    let mut matches: HashMap<String, Vec<Value>> = HashMap::new();
    let mut unclaimed = Vec::new();
    let ids: HashSet<_> = attempts.iter().map(|a| a.id.as_str()).collect();
    for e in engine {
        if let Some(id) = e.owner.filter(|k| ids.contains(k.as_str())) {
            matches.entry(id).or_default().push(e.data);
        } else {
            unclaimed.push(e.data);
        }
    }
    let (mut live, mut recent) = (Vec::new(), Vec::new());
    for a in attempts {
        let mut o = a.data;
        let mut connections = matches.remove(&a.id).unwrap_or_default();
        connections.reverse();
        if let Some(c) = o.get("client") {
            let qoe = qoe_summary(c, &connections);
            o.push("qoe", qoe);
        }
        o.push("engine", connections);
        if o.get("client").is_some_and(|c| running(c.s("outcome")))
            && o.n("heard_s_ago") < LIVE_FOR.as_secs_f64()
        {
            live.push(o);
        } else {
            recent.push(o);
        }
    }
    let mut v = Value::obj();
    v.push("live", live);
    v.push("recent", recent);
    v.push("engine_only", unclaimed);
    v
}

#[cfg(test)]
mod redact_tests {
    use super::looks_like_link_or_path as hide;

    #[test]
    fn keeps_cache_ratios_and_hides_links_and_paths() {
        assert!(!hide("to_ms=65649 cache=hit cov=611717760/48904671872"));
        assert!(!hide("open_ms=1134 warmth=cold cache_b=0/48904671872"));
        assert!(!hide("read failed: Broken pipe (os error 32)"));
        assert!(hide("https://cdn.example/f.mkv"));
        assert!(hide("/srv/data/media/Movies/X (2001)/X.mkv"));
        assert!(hide("Movies/X.mkv"));
        assert!(hide("C:\\films\\x.mkv"));
        assert!(hide("token?k=1"));
        assert!(hide("cov=1/2 at /srv/x"));
    }
}
