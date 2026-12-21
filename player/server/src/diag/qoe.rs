//! Deterministic Quality-of-Experience (QoE) rollup from client events and engine records.

use crate::json::JsonExt;
use crate::json::Value;

const SUSTAINED_WINDOW_MS: i64 = 30_000;

/// Merges overlapping `[start, end)` intervals (ms) and returns sorted disjoint intervals.
fn merge_intervals(mut ivs: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    ivs.retain(|(s, e)| e > s);
    ivs.sort_by_key(|(s, e)| (*s, *e));
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (s, e) in ivs {
        if let Some(last) = out.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

fn intervals_total(ivs: &[(i64, i64)]) -> i64 {
    ivs.iter().map(|(s, e)| (e - s).max(0)).sum()
}

fn p_sorted(sorted: &[i64], pct: usize) -> i64 {
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

#[derive(Default)]
struct SpanTrack {
    open: Option<i64>,
    spans: Vec<(i64, i64)>,
}

impl SpanTrack {
    fn start(&mut self, ms: i64) {
        if self.open.is_none() {
            self.open = Some(ms);
        }
    }
    fn restart(&mut self, ms: i64) {
        if let Some(s) = self.open.replace(ms) {
            self.spans.push((s, ms));
        }
    }
    fn end(&mut self, ms: i64) -> Option<(i64, i64)> {
        let s = self.open.take()?;
        self.spans.push((s, ms));
        Some((s, ms))
    }
}

#[derive(Default)]
struct QoeState {
    stall: SpanTrack,
    nav: SpanTrack,
    pause: SpanTrack,
    warning: SpanTrack,
    freeze: SpanTrack,
    spinner_spans: Vec<(i64, i64)>,
    open_spinner: Option<(i64, bool)>,
    open_net: Option<i64>,
    nav_starts: Vec<(i64, Option<i64>, Option<i64>)>,
    viewing_stalls: i64,
    warning_count: i64,
    freeze_count: i64,
    confirmed_net_events: i64,
}

impl QoeState {
    fn close_all(&mut self, ms: i64) {
        self.stall.end(ms);
        self.nav.end(ms);
        self.pause.end(ms);
        self.warning.end(ms);
        if let Some(iv) = self.freeze.end(ms) {
            self.stall.spans.push(iv);
        }
        if let Some((s, is_nav)) = self.open_spinner.take() {
            self.spinner_spans.push((s, ms));
            if !is_nav {
                self.stall.spans.push((s, ms));
            }
        }
        if let Some(s) = self.open_net.take() {
            if self.nav.open.is_none() {
                self.stall.spans.push((s, ms));
            }
        }
    }
}

/// Computes a deterministic Quality of Experience summary from an attempt's client report
/// and linked engine connections. Never invents zeros for unavailable metrics: missing
/// signals stay omitted / `unknown`.
pub(super) fn qoe_summary(client: &Value, engines: &[Value]) -> Value {
    let mut q = Value::obj();
    let events = client.get("events").map(Value::arr).unwrap_or_default();
    let age_ms = client
        .get("age_ms")
        .and_then(Value::as_f64)
        .map(|n| n.max(0.0) as i64);
    let first_frame_ms = client
        .get("first_frame_ms")
        .and_then(Value::as_f64)
        .map(|n| n.max(0.0) as i64);
    let dropped_events = client
        .get("dropped_events")
        .and_then(Value::as_f64)
        .map(|n| n.max(0.0) as i64)
        .unwrap_or(0);
    let end_ms = age_ms.unwrap_or_else(|| {
        events
            .last()
            .and_then(|e| e.arr().first()?.as_f64())
            .map_or(0, |n| n.max(0.0) as i64)
    });

    let mut ui_reported = client
        .get("ui_telemetry")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut st = QoeState::default();

    for ev in events {
        let a = ev.arr();
        let (Some(ms_f), Some(kind)) = (
            a.first().and_then(Value::as_f64),
            a.get(1).and_then(Value::as_str),
        ) else {
            continue;
        };
        let ms = ms_f.max(0.0) as i64;
        let detail = a.get(2).and_then(Value::as_str).unwrap_or("");
        let phase_name = detail.split_whitespace().next().unwrap_or("");

        match kind {
            "seek" | "skip" | "commit_scrub" => {
                st.stall.end(ms);
                st.nav.restart(ms);
                st.nav_starts.push((ms, None, None));
            }
            "seek_frame" => {
                if let Some(last) = st.nav_starts.last_mut().filter(|l| l.1.is_none()) {
                    last.1 = Some(ms);
                }
            }
            "stall" => {
                st.viewing_stalls += 1;
                st.stall.start(ms);
            }
            "phase" if phase_name == "ready" => {
                st.stall.end(ms);
                st.nav.end(ms);
                if let Some(last) = st.nav_starts.last_mut().filter(|l| l.2.is_none()) {
                    last.2 = Some(ms);
                }
            }
            "phase" if matches!(phase_name, "ended" | "failed") => {
                st.stall.end(ms);
                st.nav.end(ms);
            }
            "pause" => st.pause.start(ms),
            "play" => {
                st.pause.end(ms);
            }
            "network" if phase_name == "trouble" => {
                st.confirmed_net_events += 1;
                st.open_net.get_or_insert(ms);
            }
            "network" if phase_name == "recovered" => {
                if let Some(s) = st.open_net.take() {
                    if st.nav.open.is_none() {
                        st.stall.spans.push((s, ms));
                    }
                }
            }
            "ui_spinner" => {
                ui_reported = true;
                if detail.starts_with("shown") && st.open_spinner.is_none() {
                    st.open_spinner = Some((ms, detail.contains("|nav")));
                } else if detail.starts_with("hidden") {
                    if let Some((s, is_nav)) = st.open_spinner.take() {
                        st.spinner_spans.push((s, ms));
                        if !is_nav {
                            st.stall.spans.push((s, ms));
                        }
                    }
                }
            }
            "ui_warning" => {
                ui_reported = true;
                if detail.starts_with("shown") {
                    st.warning_count += 1;
                    st.warning.restart(ms);
                } else if detail.starts_with("hidden") {
                    st.warning.end(ms);
                }
            }
            "ui_freeze" => {
                ui_reported = true;
                if detail.starts_with("started") {
                    st.freeze_count += 1;
                    st.freeze.start(ms);
                } else if detail.starts_with("ended") {
                    if let Some(iv) = st.freeze.end(ms) {
                        st.stall.spans.push(iv);
                    }
                }
            }
            "close" => st.close_all(ms),
            _ => {}
        }
    }
    st.close_all(end_ms);

    let merged_interruptions = merge_intervals(st.stall.spans);
    let merged_nav = merge_intervals(st.nav.spans);
    let reported_stall_ms = client
        .get("stall_ms")
        .and_then(Value::as_f64)
        .map(|n| n.max(0.0) as i64);
    let interruption_ms = if !merged_interruptions.is_empty() {
        let ev_ms = intervals_total(&merged_interruptions);
        if dropped_events > 0 {
            ev_ms.max(reported_stall_ms.unwrap_or(0))
        } else {
            ev_ms
        }
    } else {
        reported_stall_ms.unwrap_or_default()
    };
    q.push("interruption_ms", interruption_ms);
    q.push(
        "viewing_stalls",
        client
            .get("stalls")
            .and_then(Value::as_f64)
            .map_or(st.viewing_stalls, |n| {
                (n.max(0.0) as i64).max(st.viewing_stalls)
            }),
    );
    q.push("navigation_count", st.nav_starts.len() as i64);
    q.push("navigation_ms", intervals_total(&merged_nav));

    let (mut seek_to_frame, mut time_to_sustained) = (Vec::new(), Vec::new());
    for (idx, &(start, sf, ready)) in st.nav_starts.iter().enumerate() {
        if let Some(f) = sf {
            seek_to_frame.push((f - start).max(0));
        }
        let next_nav = st
            .nav_starts
            .get(idx + 1)
            .map_or(end_ms, |(ns, _, _)| *ns)
            .max(start);
        if let Some(mut candidate) = ready {
            for &(is, ie) in &merged_interruptions {
                if ie <= candidate {
                    continue;
                }
                if is >= next_nav || is - candidate >= SUSTAINED_WINDOW_MS {
                    break;
                }
                candidate = ie.min(next_nav);
            }
            let until = candidate.saturating_add(SUSTAINED_WINDOW_MS);
            if until <= next_nav
                && !st
                    .pause
                    .spans
                    .iter()
                    .any(|&(s, e)| s < until && e > candidate)
            {
                time_to_sustained.push((candidate - start).max(0));
            }
        }
    }
    if !seek_to_frame.is_empty() {
        seek_to_frame.sort_unstable();
        q.push("seek_to_frame_p50_ms", p_sorted(&seek_to_frame, 50));
        q.push("seek_to_frame_max_ms", *seek_to_frame.last().unwrap());
    }
    if !time_to_sustained.is_empty() {
        time_to_sustained.sort_unstable();
        q.push("time_to_sustained_p50_ms", p_sorted(&time_to_sustained, 50));
        q.push(
            "time_to_sustained_max_ms",
            *time_to_sustained.last().unwrap(),
        );
    }

    if let Some(ff) = first_frame_ms.filter(|&ff| end_ms >= ff && dropped_events == 0) {
        let mut breaks = Vec::new();
        breaks.extend_from_slice(&merged_interruptions);
        breaks.extend_from_slice(&merged_nav);
        breaks.extend_from_slice(&st.pause.spans);
        let (mut cur, mut best) = (ff, 0i64);
        for (bs, be) in merge_intervals(breaks) {
            if be <= ff {
                continue;
            }
            let s = bs.max(ff);
            best = best.max(s.saturating_sub(cur));
            cur = cur.max(be.min(end_ms));
        }
        q.push(
            "longest_uninterrupted_ms",
            best.max(end_ms.saturating_sub(cur)),
        );
    }

    let net_trouble = client
        .get("network_trouble")
        .and_then(Value::as_f64)
        .map(|n| (n.max(0.0) as i64).max(st.confirmed_net_events))
        .unwrap_or(st.confirmed_net_events);
    q.push("confirmed_network_trouble", net_trouble);
    if let Some(vs) = client.get("video_stalls").and_then(Value::as_f64) {
        q.push("decoder_stalls", vs.max(0.0) as i64);
    }
    if let (Some(shown), Some(dropped)) = (
        client.get("frames_shown").and_then(Value::as_f64),
        client.get("frames_dropped").and_then(Value::as_f64),
    ) {
        q.push("frames_shown", shown.max(0.0) as i64);
        q.push("frames_dropped", dropped.max(0.0) as i64);
    }

    if ui_reported {
        q.push("ui_telemetry", "reported");
        q.push(
            "ui_spinner_ms",
            intervals_total(&merge_intervals(st.spinner_spans)),
        );
        q.push("ui_warning_count", st.warning_count);
        q.push(
            "ui_warning_ms",
            intervals_total(&merge_intervals(st.warning.spans)),
        );
        q.push("ui_freeze_count", st.freeze_count);
        q.push(
            "ui_freeze_ms",
            intervals_total(&merge_intervals(st.freeze.spans)),
        );
    } else {
        q.push("ui_telemetry", "unknown");
    }
    if dropped_events > 0 {
        q.push("omitted_events", dropped_events);
        q.push("incomplete", true);
    }
    if let Some(pw) = client.get("prewarmed").and_then(Value::as_bool) {
        q.push("prewarmed", pw);
    }
    if let Some(e) = engines.first() {
        let w = e.s("warmth");
        q.push("index_warmth", if w.is_empty() { "unknown" } else { w });
        if let Some(cb) = e.get("cache_before").filter(|c| c.n("total_bytes") > 0.0) {
            let label = if cb.n("cached_bytes") == 0.0 && cb.n("mem_bytes") == 0.0 {
                "cold"
            } else if cb.n("cached_bytes") >= cb.n("total_bytes") {
                "warm"
            } else {
                "partial"
            };
            q.push("cache_warmth", label);
            q.push("cache_before_pct", cb.n("pct"));
            if let Some(ca) = e.get("cache_after") {
                q.push("cache_after_pct", ca.n("pct"));
            }
        } else {
            q.push("cache_warmth", "unknown");
        }
    } else {
        q.push("index_warmth", "unknown");
        q.push("cache_warmth", "unknown");
    }
    q
}
