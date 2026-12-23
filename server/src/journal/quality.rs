//! How a playing felt, worked out from what the app and the server say of it: the time lost
//! to waits, how long a jump took, and what the screen showed meanwhile. What nobody told is
//! left out or `unknown`, never 0.

use super::{add, events, percentile};
use shared::json::Value;

/// After a jump, the film has to run this long before it counts as going again.
const GOING_AGAIN: i64 = 3_000;

/// From when to when, in ms into the playing.
type Span = (i64, i64);

/// The times something went on: it starts with one event and stops with another.
#[derive(Default)]
struct Spans {
    since: Option<i64>,
    past: Vec<Span>,
}

impl Spans {
    fn start(&mut self, at: i64) {
        self.since.get_or_insert(at);
    }

    fn stop(&mut self, at: i64) -> Option<Span> {
        let span = (self.since.take()?, at);
        self.past.push(span);
        Some(span)
    }

    fn total(&self) -> i64 {
        total(&joined(self.past.iter().copied()))
    }
}

fn total(spans: &[Span]) -> i64 {
    spans.iter().map(|(from, to)| to - from).sum()
}

/// Sorted, and those that overlap made one, so that no moment counts twice.
fn joined(spans: impl IntoIterator<Item = Span>) -> Vec<Span> {
    let mut spans: Vec<Span> = spans.into_iter().filter(|(from, to)| to > from).collect();
    spans.sort_unstable();
    spans.dedup_by(|next, last| {
        let touch = next.0 <= last.1;
        if touch {
            last.1 = last.1.max(next.1);
        }
        touch
    });
    spans
}

/// A jump: when, when its picture came, and when it was ready to play on.
struct Jump {
    at: i64,
    picture: Option<i64>,
    ready: Option<i64>,
}

#[derive(Default)]
struct Story {
    stalled: Spans,
    jumping: Spans,
    paused: Spans,
    spinner: Spans,
    /// The spinner on screen is for a jump, not for a wait.
    spinner_for_jump: bool,
    warning: Spans,
    frozen: Spans,
    offline: Spans,
    /// Whatever kept the viewer from watching, jumps apart.
    waits: Vec<Span>,
    jumps: Vec<Jump>,
    stalls: i64,
    warnings: i64,
    freezes: i64,
    network_troubles: i64,
    /// This app tells what its screen shows. Older ones didn't.
    screen_told: bool,
}

impl Story {
    fn read(&mut self, ms: i64, kind: &str, detail: &str) {
        let word = detail.split([' ', '|']).next().unwrap_or("");
        self.screen_told |= kind.starts_with("ui_");
        match (kind, word) {
            ("seek" | "skip" | "commit_scrub", _) => {
                self.end_stall(ms);
                self.jumping.stop(ms);
                self.jumping.start(ms);
                self.jumps.push(Jump {
                    at: ms,
                    picture: None,
                    ready: None,
                });
            }
            ("seek_frame", _) => {
                if let Some(j) = self.jumps.last_mut() {
                    j.picture.get_or_insert(ms);
                }
            }
            ("phase", "ready" | "ended" | "failed") => {
                self.end_stall(ms);
                self.jumping.stop(ms);
                if let Some(j) = self.jumps.last_mut().filter(|_| word == "ready") {
                    j.ready.get_or_insert(ms);
                }
            }
            ("stall", _) => {
                self.stalls += 1;
                self.stalled.start(ms);
            }
            ("pause", _) => self.paused.start(ms),
            ("play", _) => _ = self.paused.stop(ms),
            ("network", "trouble") => {
                self.network_troubles += 1;
                self.offline.start(ms);
            }
            ("network", "recovered") => self.end_offline(ms),
            ("ui_spinner", "shown") => {
                if self.spinner.since.is_none() {
                    self.spinner_for_jump = detail.contains("|nav");
                }
                self.spinner.start(ms);
            }
            ("ui_spinner", "hidden") => self.end_spinner(ms),
            ("ui_warning", "shown") => {
                self.warnings += 1;
                self.warning.stop(ms);
                self.warning.start(ms);
            }
            ("ui_warning", "hidden") => _ = self.warning.stop(ms),
            ("ui_freeze", "started") => {
                self.freezes += 1;
                self.frozen.start(ms);
            }
            ("ui_freeze", "ended") => self.end_frozen(ms),
            ("close", _) => self.end(ms),
            _ => {}
        }
    }

    fn end_stall(&mut self, ms: i64) {
        self.waits.extend(self.stalled.stop(ms));
    }

    fn end_frozen(&mut self, ms: i64) {
        self.waits.extend(self.frozen.stop(ms));
    }

    fn end_spinner(&mut self, ms: i64) {
        let span = self.spinner.stop(ms);
        self.waits.extend(span.filter(|_| !self.spinner_for_jump));
    }

    fn end_offline(&mut self, ms: i64) {
        let span = self.offline.stop(ms);
        let jumping = self.jumping.since.is_some();
        self.waits.extend(span.filter(|_| !jumping));
    }

    /// Whatever still goes on stops here.
    fn end(&mut self, ms: i64) {
        self.end_stall(ms);
        self.jumping.stop(ms);
        self.paused.stop(ms);
        self.end_spinner(ms);
        self.warning.stop(ms);
        self.end_frozen(ms);
        self.end_offline(ms);
    }

    /// From each jump to its picture.
    fn to_picture(&self) -> Vec<i64> {
        let took = |j: &Jump| Some((j.picture? - j.at).max(0));
        self.jumps.iter().filter_map(took).collect()
    }

    /// From each jump until the film really ran again: not when it stalled right after, and
    /// not known when the next jump, a pause or the end came too soon to tell.
    fn to_going_again(&self, waits: &[Span], end: i64) -> Vec<i64> {
        let mut out = Vec::new();
        for (i, j) in self.jumps.iter().enumerate() {
            let next = self.jumps.get(i + 1).map_or(end, |j| j.at);
            let Some(mut runs) = j.ready else { continue };
            for &(from, to) in waits.iter().filter(|(from, _)| *from < next) {
                if to > runs && from < runs + GOING_AGAIN {
                    runs = to.min(next);
                }
            }
            let sure = runs + GOING_AGAIN;
            let pauses = &self.paused.past;
            let paused = pauses.iter().any(|&(from, to)| from < sure && to > runs);
            if sure <= next && !paused {
                out.push((runs - j.at).max(0));
            }
        }
        out
    }

    /// The longest the film ran from `first` to `end` with nothing in between.
    fn longest_run(&self, first: i64, end: i64) -> i64 {
        let all = [&self.waits, &self.jumping.past, &self.paused.past];
        let (mut best, mut runs_since) = (0, first);
        for (from, to) in joined(all.into_iter().flatten().copied()) {
            best = best.max(from - runs_since);
            runs_since = runs_since.max(to);
        }
        best.max(end - runs_since)
    }
}

/// `report` is the app's, `sent` the connections it had, the first one first.
pub fn quality(report: &Value, sent: &[Value]) -> Value {
    let told = |k: &str| {
        let n = report.get(k).and_then(Value::num);
        n.map(|n| n.max(0.0) as i64)
    };
    let mut story = Story::default();
    let mut end = 0;
    for (ms, kind, detail) in events(report) {
        story.read(ms, kind, detail);
        end = ms;
    }
    let end = told("age_ms").unwrap_or(end);
    story.end(end);

    let left_out = told("dropped_events").unwrap_or(0);
    let waits = joined(story.waits.iter().copied());
    let mut q = Value::obj();
    // With events missing, the app's own count may know of more.
    let stall_ms = told("stall_ms").unwrap_or(0);
    let waited = match total(&waits) {
        0 => stall_ms,
        ms if left_out > 0 => ms.max(stall_ms),
        ms => ms,
    };
    q.push("interruption_ms", waited);
    let most = |k: &str, seen: i64| told(k).unwrap_or(0).max(seen);
    q.push("viewing_stalls", most("stalls", story.stalls));
    q.push("navigation_count", story.jumps.len());
    q.push("navigation_ms", story.jumping.total());
    for (name, mut times) in [
        ("seek_to_frame", story.to_picture()),
        ("time_to_sustained", story.to_going_again(&waits, end)),
    ] {
        times.sort_unstable();
        if let Some(&max) = times.last() {
            q.push(&format!("{name}_p50_ms"), percentile(&times, 50));
            q.push(&format!("{name}_max_ms"), max);
        }
    }
    let first = told("first_frame_ms").filter(|&f| f <= end && left_out == 0);
    let longest = first.map(|first| story.longest_run(first, end));
    add(&mut q, "longest_uninterrupted_ms", longest);
    let troubles = most("network_trouble", story.network_troubles);
    q.push("confirmed_network_trouble", troubles);
    add(&mut q, "decoder_stalls", told("video_stalls"));
    if let Some((shown, dropped)) = told("frames_shown").zip(told("frames_dropped")) {
        q.push("frames_shown", shown);
        q.push("frames_dropped", dropped);
    }
    let yes = |k: &str| report.get(k).and_then(Value::bool);
    if story.screen_told || yes("ui_telemetry") == Some(true) {
        q.push("ui_telemetry", "reported");
        q.push("ui_spinner_ms", story.spinner.total());
        q.push("ui_warning_count", story.warnings);
        q.push("ui_warning_ms", story.warning.total());
        q.push("ui_freeze_count", story.freezes);
        q.push("ui_freeze_ms", story.frozen.total());
    } else {
        q.push("ui_telemetry", "unknown");
    }
    if left_out > 0 {
        q.push("omitted_events", left_out);
        q.push("incomplete", true);
    }
    // Older apps call it `prewarmed`.
    let head_started = yes("head_started").or_else(|| yes("prewarmed"));
    add(&mut q, "head_started", head_started);
    say_warmth(&mut q, sent.first());
    q
}

/// How much was ready when the playing began: the film's index, and the film itself.
fn say_warmth(q: &mut Value, first: Option<&Value>) {
    let index = first.map_or("", |s| s.s("warmth"));
    q.push(
        "index_warmth",
        if index.is_empty() { "unknown" } else { index },
    );
    let stored = first.and_then(|s| s.get("cache_before"));
    let Some(stored) = stored.filter(|c| c.n("total_bytes") > 0.0) else {
        return q.push("cache_warmth", "unknown");
    };
    let warmth = match stored.n("cached_bytes") {
        have if have >= stored.n("total_bytes") => "warm",
        have if have + stored.n("mem_bytes") > 0.0 => "partial",
        _ => "cold",
    };
    q.push("cache_warmth", warmth);
    q.push("cache_before_pct", stored.n("pct"));
    let after = first.and_then(|s| s.get("cache_after"));
    add(q, "cache_after_pct", after.map(|c| c.n("pct")));
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::json::parse;

    #[test]
    fn eight_stalls_after_eight_jumps_are_told_apart_from_the_jumps() {
        // A real evening, made anonymous. That app didn't tell what its screen showed.
        let q = quality(
            &parse(
                r#"{"age_ms":199000,"first_frame_ms":600,"stalls":8,"stall_ms":19890,
                "network_trouble":0,"events":[
                [0,"phase","opening"],[600,"first_frame",""],[700,"phase","ready"],
                [3000,"commit_scrub","to_ms=508000"],[5000,"seek_frame",""],[5200,"phase","ready"],
                [12900,"stall",""],[15500,"phase","ready"],
                [22000,"commit_scrub","to_ms=2371000"],[23000,"seek_frame",""],[23200,"phase","ready"],
                [33700,"stall",""],[36900,"phase","ready"],
                [45000,"skip","by_ms=19000"],[46100,"seek_frame",""],[46300,"phase","ready"],
                [48000,"stall",""],[52500,"phase","ready"],
                [57000,"commit_scrub","to_ms=6271000"],[58800,"seek_frame",""],[59000,"phase","ready"],
                [73000,"stall",""],[74700,"phase","ready"],
                [119000,"commit_scrub","to_ms=4915000"],[120600,"seek_frame",""],[120800,"phase","ready"],
                [128000,"stall",""],[130500,"phase","ready"],
                [132000,"skip","by_ms=19000"],[133000,"seek_frame",""],[133200,"phase","ready"],
                [134000,"stall",""],[135200,"phase","ready"],
                [138000,"skip","by_ms=19000"],[139000,"seek_frame",""],[139200,"phase","ready"],
                [140000,"stall",""],[141190,"phase","ready"],
                [145000,"skip","by_ms=-40000"],[146000,"seek_frame",""],[146200,"phase","ready"],
                [147000,"stall",""],[150000,"phase","ready"],
                [199000,"close",""]]}"#,
            )
            .unwrap(),
            &[],
        );
        assert_eq!(q.n("interruption_ms"), 19890.0);
        assert_eq!(q.n("viewing_stalls"), 8.0);
        assert_eq!(q.n("confirmed_network_trouble"), 0.0);
        assert_eq!(q.n("navigation_count"), 8.0);
        assert_eq!(q.s("ui_telemetry"), "unknown");
        assert!(q.get("ui_warning_count").is_none());
        // A stall right after a jump is part of the wait for it.
        assert_eq!(q.n("seek_to_frame_max_ms"), 2000.0);
        assert_eq!(q.n("time_to_sustained_max_ms"), 7500.0);
        assert_eq!(q.n("longest_uninterrupted_ms"), 49_000.0);
    }

    #[test]
    fn a_head_start_is_known_by_its_old_name_too() {
        for name in ["head_started", "prewarmed"] {
            let q = quality(&parse(&format!(r#"{{"{name}":true}}"#)).unwrap(), &[]);
            assert_eq!(q.get("head_started").and_then(Value::bool), Some(true));
        }
    }

    #[test]
    fn nothing_is_claimed_that_was_not_seen() {
        let report = r#"{"age_ms":9000,"events":[[0,"seek",""],[100,"phase","ready"],
            [500,"pause",""],[5000,"play",""],[8000,"skip",""],[8500,"phase","ready"]]}"#;
        let sent = r#"{"cache_before":{"cached_bytes":4096,"total_bytes":45000000000,"pct":0}}"#;
        let q = quality(&parse(report).unwrap(), &[parse(sent).unwrap()]);
        assert!(q.get("time_to_sustained_p50_ms").is_none());
        assert_eq!(q.s("cache_warmth"), "partial");
    }

    #[test]
    fn a_moment_counts_once_however_many_things_went_wrong_in_it() {
        let report = r#"{"age_ms":40000,"first_frame_ms":1000,"stalls":1,"stall_ms":5000,"events":[
            [1000,"first_frame",""],[1100,"phase","ready"],
            [10000,"stall","pos_ms=9000 buf_ms=0"],[10000,"ui_spinner","shown|viewing"],
            [11000,"ui_freeze","started|pos_ms=9000"],[12000,"ui_warning","shown|kind=buffering"],
            [14000,"ui_freeze","ended|dur_ms=3000"],[15000,"phase","ready pos_ms=9100"],
            [15000,"ui_spinner","hidden|dur_ms=5000"],[15000,"ui_warning","hidden|kind=buffering"],
            [40000,"close",""]]}"#;
        let q = quality(&parse(report).unwrap(), &[]);
        assert_eq!(q.n("interruption_ms"), 5000.0);
        assert_eq!(q.s("ui_telemetry"), "reported");
        assert_eq!(q.n("ui_warning_count"), 1.0);
        assert_eq!(q.n("ui_warning_ms"), 3000.0);
        assert_eq!(q.n("ui_spinner_ms"), 5000.0);
        assert_eq!(q.n("ui_freeze_ms"), 3000.0);
        assert_eq!(q.n("longest_uninterrupted_ms"), 25000.0);
    }
}
