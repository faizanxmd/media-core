//! Evidence-based release evaluation, scoring, ranking, and recommendation.

use super::{cap, Prefs, Rule, CRITERIA, PROBE_MAX, REASON_MAX};
use crate::json::JsonExt;
use crate::json::Value;
use crate::torbox::Release;

// ---------- Evidence ----------

/// What a criterion's evidence says about one release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// The file itself shows it.
    Confirmed,
    /// The release name says so; the file wasn't read or doesn't say.
    Labelled,
    /// The file or its name shows otherwise.
    Unmet,
    /// Nothing says either way.
    Unknown,
}

impl State {
    fn ok(self) -> bool {
        matches!(self, State::Confirmed | State::Labelled)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Check {
    pub key: &'static str,
    pub label: String,
    pub required: bool,
    pub state: State,
    /// Short evidence, e.g. "Labelled IMAX, 2.40:1 frame".
    pub note: String,
}

/// Facts about the title from the catalog: never from a model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TitleFacts {
    /// The original language's English name ("English", "Spanish"), when known.
    pub language: String,
    /// Runtime in minutes, when known.
    pub runtime: i64,
}

/// One frame's active picture ratio from the single spot check, when one ran.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub ratio: f64,
    /// Seconds into the file.
    pub at: u64,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub release: Release,
    /// The probed file (`MInfo`), when it was read.
    pub media: Option<Value>,
    pub spot: Option<Spot>,
}

/// Lower-case words of a release's name, punctuation as spaces.
fn words(r: &Release) -> String {
    let raw = format!(" {} {} ", r.title, r.filename).to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        out.push(if c.is_ascii_alphanumeric() || c == '+' {
            c
        } else {
            ' '
        });
    }
    format!(" {} ", out.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn has(w: &str, phrase: &str) -> bool {
    w.contains(&format!(" {phrase} "))
}

/// Language names a release name may carry, by short tag.
const NAME_LANGS: &[(&str, &str)] = &[
    ("eng", "English"),
    ("english", "English"),
    ("hin", "Hindi"),
    ("hindi", "Hindi"),
    ("spa", "Spanish"),
    ("spanish", "Spanish"),
    ("esp", "Spanish"),
    ("latino", "Spanish"),
    ("fre", "French"),
    ("fra", "French"),
    ("french", "French"),
    ("vff", "French"),
    ("truefrench", "French"),
    ("ger", "German"),
    ("german", "German"),
    ("deu", "German"),
    ("ita", "Italian"),
    ("italian", "Italian"),
    ("rus", "Russian"),
    ("russian", "Russian"),
    ("jpn", "Japanese"),
    ("japanese", "Japanese"),
    ("kor", "Korean"),
    ("korean", "Korean"),
    ("chi", "Chinese"),
    ("chinese", "Chinese"),
    ("por", "Portuguese"),
    ("portuguese", "Portuguese"),
    ("tam", "Tamil"),
    ("tamil", "Tamil"),
    ("tel", "Telugu"),
    ("telugu", "Telugu"),
    ("ara", "Arabic"),
    ("arabic", "Arabic"),
    ("pol", "Polish"),
    ("polish", "Polish"),
    ("ukr", "Ukrainian"),
    ("ukrainian", "Ukrainian"),
    ("tur", "Turkish"),
    ("turkish", "Turkish"),
    ("dutch", "Dutch"),
    ("nld", "Dutch"),
];

/// A language's English name from a name or code ("hi", "Hindi", "hin"); "" when unknown.
pub fn language_name(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() || s.len() > 30 {
        return String::new();
    }
    let lower = s.to_ascii_lowercase();
    if let Some((_, n)) = NAME_LANGS.iter().find(|(k, _)| *k == lower) {
        return n.to_string();
    }
    let n = crate::names::lang_name(&lower);
    if !n.is_empty() && !n.eq_ignore_ascii_case("unknown") {
        return n.to_string();
    }
    String::new()
}

/// Languages named in a release name, and whether it says MULTI or dual audio.
fn name_languages(w: &str) -> (Vec<String>, bool) {
    let mut out: Vec<String> = Vec::new();
    for tok in w.split_whitespace() {
        if let Some((_, n)) = NAME_LANGS.iter().find(|(k, _)| *k == tok) {
            if !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        }
    }
    let multi = has(w, "multi") || has(w, "dual") || has(w, "dual audio");
    (out, multi)
}

/// Audio track languages from a probed file (tracks are "DD+ 5.1 · English").
fn media_languages(m: &Value) -> Option<Vec<String>> {
    let tracks = m.get("tracks")?.arr();
    if tracks.is_empty() {
        return None;
    }
    let langs: Vec<String> = tracks
        .iter()
        .filter_map(|t| t.as_str()?.rsplit_once(" · ").map(|(_, l)| l.to_string()))
        .collect();
    (!langs.is_empty()).then_some(langs)
}

fn media_tracks(m: &Value) -> Vec<String> {
    m.get("tracks")
        .map(Value::arr)
        .unwrap_or_default()
        .iter()
        .filter_map(|t| t.as_str().map(str::to_ascii_lowercase))
        .chain(std::iter::once(m.s("audio").to_ascii_lowercase()).filter(|s| !s.is_empty()))
        .collect()
}

fn lossless_text(s: &str) -> bool {
    ["truehd", "dts-hd ma", "dts:x", "flac", "pcm", "lpcm"]
        .iter()
        .any(|k| s.contains(k))
}

/// Resolution rank: 4 = 4K, 3 = 1080p, 2 = 720p, 1 = lower, 0 = unknown.
fn res_rank(label: &str) -> u8 {
    match label {
        "4K" | "8K" => 4,
        "1080p" => 3,
        "720p" => 2,
        "" => 0,
        _ => 1,
    }
}

/// Source rank: 4 remux, 3 Blu-ray encode or WEB-DL, 2 WEBRip or unknown, 1 TV, DVD or screener.
fn source_rank(w: &str) -> u8 {
    if has(w, "remux") || has(w, "bdremux") {
        4
    } else if has(w, "web dl")
        || has(w, "webdl")
        || has(w, "bluray")
        || has(w, "blu ray")
        || has(w, "bdrip")
        || has(w, "brrip")
    {
        3
    } else if has(w, "hdtv") || has(w, "dvdrip") || has(w, "dvd") || has(w, "sdtv") || has(w, "scr")
    {
        1
    } else {
        2
    }
}

fn source_label(w: &str) -> &'static str {
    if has(w, "remux") || has(w, "bdremux") {
        "remux"
    } else if has(w, "web dl") || has(w, "webdl") {
        "WEB-DL"
    } else if has(w, "webrip") {
        "WEBRip"
    } else if has(w, "bluray") || has(w, "blu ray") || has(w, "bdrip") || has(w, "brrip") {
        "Blu-ray"
    } else if has(w, "hdtv") {
        "HDTV"
    } else {
        ""
    }
}

/// What a release is, as best the evidence says.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    pub res: String,
    /// "Dolby Vision", "HDR10+", "HDR10", "HLG", "HDR", or "" (SDR or unknown).
    pub hdr: String,
    pub source: &'static str,
    pub mbps: Option<f64>,
    /// Coded frame (w, h) from the probe.
    pub frame: Option<(u32, u32)>,
    pub languages: Vec<String>,
    pub audio: String,
    pub probed: bool,
    /// The only audio named is in a language other than the title's own: a dub.
    pub dub: bool,
}

fn facts_of(c: &Candidate, title: &TitleFacts) -> Facts {
    let w = words(&c.release);
    let m = c.media.as_ref();
    let res = m
        .map(|m| m.s("res").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| c.release.resolution.clone());
    let hdr = match m {
        Some(m) => m.s("hdr").to_string(),
        None => {
            if has(&w, "dv") || has(&w, "dovi") || has(&w, "dolby vision") {
                "Dolby Vision".into()
            } else if has(&w, "hdr10+") {
                "HDR10+".into()
            } else if has(&w, "hdr10") {
                "HDR10".into()
            } else if has(&w, "hdr") {
                "HDR".into()
            } else {
                String::new()
            }
        }
    };
    let mbps = m.map(|m| m.n("mbps")).filter(|&x| x > 0.0).or_else(|| {
        (title.runtime > 0 && c.release.size_bytes > 0)
            .then(|| c.release.size_bytes as f64 * 8.0 / (title.runtime as f64 * 60.0) / 1e6)
    });
    let frame = m.and_then(|m| {
        let (w, h) = (m.n("w") as u32, m.n("h") as u32);
        (w > 0 && h > 0).then_some((w, h))
    });
    let (named, multi) = name_languages(&w);
    let languages = m.and_then(media_languages).unwrap_or(named);
    let dub = !title.language.is_empty()
        && !languages.is_empty()
        && !(multi && m.is_none())
        && !languages.contains(&title.language);
    let audio = m.map(|m| m.s("audio").to_string()).unwrap_or_default();
    Facts {
        res,
        hdr,
        source: source_label(&w),
        mbps,
        frame,
        languages,
        audio,
        probed: m.is_some(),
        dub,
    }
}

fn starved(f: &Facts) -> bool {
    let floor = match res_rank(&f.res) {
        4 => 6.0,
        3 => 2.5,
        2 => 1.2,
        _ => 0.0,
    };
    f.mbps.is_some_and(|b| b < floor)
}

fn label_of(key: &str, r: &Rule) -> String {
    match (key, r.value.as_str()) {
        ("framing", "original") => "Original framing".into(),
        ("framing", "imax") => "Expanded IMAX".into(),
        ("framing", "open_matte") => "Open matte".into(),
        ("framing", "ratio") => format!("{}:1 framing", r.param),
        ("picture", "4k") => "4K".into(),
        ("picture", "1080p") => "1080p".into(),
        ("picture", "disc") => "Disc quality".into(),
        ("hdr", "hdr") => "HDR".into(),
        ("hdr", "dv") => "Dolby Vision".into(),
        ("hdr", "hdr10") => "HDR10".into(),
        ("hdr", "sdr") => "SDR".into(),
        ("language", "english") => "English audio".into(),
        ("language", "original") => "Original-language audio".into(),
        ("language", "other") => format!("{} audio", r.param),
        ("audio", "lossless") => "Lossless audio".into(),
        ("audio", "atmos") => "Atmos".into(),
        ("size", "max") => format!("Under {} GB", r.param),
        _ => r.value.clone(),
    }
}

fn check_one(
    key: &'static str,
    r: &Rule,
    c: &Candidate,
    f: &Facts,
    title: &TitleFacts,
) -> (State, String) {
    let w = words(&c.release);
    let m = c.media.as_ref();
    let ratio = f.frame.map(|(w, h)| w as f64 / h as f64);
    match (key, r.value.as_str()) {
        ("framing", "imax") | ("framing", "open_matte") => {
            let (claim, name) = if r.value == "imax" {
                (has(&w, "imax"), "IMAX")
            } else {
                (has(&w, "open matte") || has(&w, "openmatte"), "open matte")
            };
            if !claim {
                return (State::Unmet, format!("Not labelled {name}"));
            }
            match ratio {
                Some(x) if x > 2.0 => (State::Unmet, format!("Labelled {name}, {x:.2}:1 frame")),
                _ => {
                    let spot = c
                        .spot
                        .map(|s| format!(", one frame {:.2}:1", s.ratio))
                        .unwrap_or_default();
                    (State::Labelled, format!("Labelled {name}{spot}"))
                }
            }
        }
        ("framing", "original") => {
            if has(&w, "imax") || has(&w, "open matte") || has(&w, "openmatte") {
                (State::Unmet, "Labelled expanded framing".into())
            } else {
                (State::Labelled, "No expanded-framing label".into())
            }
        }
        ("framing", "ratio") => {
            let want: f64 = r.param.parse().unwrap_or(0.0);
            match ratio {
                Some(x) if (x - want).abs() < 0.04 => (State::Confirmed, format!("{x:.2}:1 frame")),
                Some(x) if x > want + 0.04 => (State::Unmet, format!("{x:.2}:1 frame")),
                Some(x) => (
                    State::Unknown,
                    format!("{x:.2}:1 frame, picture not measured"),
                ),
                None => (State::Unknown, "Frame not read".into()),
            }
        }
        ("picture", "4k") | ("picture", "1080p") => {
            let want = if r.value == "4k" { "4K" } else { "1080p" };
            match (f.res.as_str(), m.is_some()) {
                ("", _) => (State::Unknown, "Resolution not stated".into()),
                (x, true) if x == want => (State::Confirmed, format!("{x} file")),
                (x, false) if x == want => (State::Labelled, format!("Labelled {x}")),
                (x, true) if c.release.resolution == want => {
                    (State::Unmet, format!("Labelled {want}, file is {x}"))
                }
                (x, _) => (State::Unmet, x.to_string()),
            }
        }
        ("picture", "disc") => {
            if source_rank(&w) == 4 {
                (State::Labelled, "Labelled remux".into())
            } else if f.source.is_empty() {
                (State::Unknown, "Source not stated".into())
            } else {
                (State::Unmet, f.source.to_string())
            }
        }
        ("hdr", value) => {
            let h = f.hdr.as_str();
            let dv_with_hdr10 = h.starts_with("Dolby Vision") && !h.ends_with(" 5");
            let ok = match value {
                "hdr" => !h.is_empty(),
                "dv" => h.starts_with("Dolby Vision"),
                "hdr10" => {
                    h.starts_with("HDR10")
                        || dv_with_hdr10
                        || (m.is_none() && (h == "HDR" || has(&w, "hdr10")))
                }
                _ => h.is_empty(),
            };
            let shown = if h.is_empty() { "SDR" } else { h };
            match (ok, m.is_some()) {
                (true, true) => (State::Confirmed, shown.to_string()),
                (true, false) if value == "sdr" => (State::Unknown, "No HDR label".into()),
                (true, false) => (State::Labelled, format!("Labelled {shown}")),
                (false, true) => (State::Unmet, shown.to_string()),
                (false, false) if h.is_empty() => (State::Unknown, "No HDR label".into()),
                (false, false) => (State::Unmet, format!("Labelled {shown}")),
            }
        }
        ("language", value) => {
            let want = match value {
                "english" => "English".to_string(),
                "original" => title.language.clone(),
                _ => r.param.clone(),
            };
            if want.is_empty() {
                return (State::Unknown, "Original language not known".into());
            }
            if let Some(langs) = m.and_then(media_languages) {
                return if langs.iter().any(|l| l.eq_ignore_ascii_case(&want)) {
                    (State::Confirmed, format!("{want} track"))
                } else {
                    (State::Unmet, format!("Tracks: {}", langs.join(", ")))
                };
            }
            let (named, multi) = name_languages(&w);
            if named.iter().any(|l| l.eq_ignore_ascii_case(&want)) {
                (State::Labelled, format!("Labelled {want}"))
            } else if !named.is_empty() && !multi {
                // Names often list only a dub, so this waits for the file's own tracks.
                (
                    State::Unknown,
                    format!("Labelled {} only", named.join(", ")),
                )
            } else if named.is_empty() && !multi && title.language.eq_ignore_ascii_case(&want) {
                // Release names list dubs, not a film's own language.
                (State::Labelled, format!("{want} by default, not named"))
            } else {
                (State::Unknown, format!("{want} not confirmed"))
            }
        }
        ("audio", value) => {
            let tracks = m.map(media_tracks).unwrap_or_default();
            let want = |s: &str| {
                if value == "lossless" {
                    lossless_text(s)
                } else {
                    s.contains("atmos")
                }
            };
            let name = if value == "lossless" {
                "Lossless"
            } else {
                "Atmos"
            };
            if !tracks.is_empty() {
                return if tracks.iter().any(|t| want(t)) {
                    (State::Confirmed, format!("{name} track"))
                } else {
                    (State::Unmet, "No such track".into())
                };
            }
            let named = if value == "lossless" {
                has(&w, "truehd")
                    || has(&w, "dts hd ma")
                    || has(&w, "dts hd")
                    || has(&w, "dtsx")
                    || has(&w, "dts x")
                    || has(&w, "flac")
                    || has(&w, "lpcm")
            } else {
                has(&w, "atmos")
            };
            let lossy = has(&w, "ddp")
                || has(&w, "dd+")
                || has(&w, "eac3")
                || has(&w, "aac")
                || has(&w, "ac3")
                || has(&w, "dd5 1")
                || has(&w, "ddp5 1");
            if named {
                (State::Labelled, format!("Labelled {name}"))
            } else if lossy && value == "lossless" {
                (State::Unmet, "Labelled lossy audio".into())
            } else {
                (State::Unknown, format!("{name} not confirmed"))
            }
        }
        ("size", _) => {
            let max: f64 = r.param.parse().unwrap_or(0.0);
            if c.release.size_bytes == 0 {
                return (State::Unknown, "Size not stated".into());
            }
            let gb = c.release.size_bytes as f64 / 1e9;
            if gb <= max {
                (State::Confirmed, format!("{gb:.1} GB"))
            } else {
                (State::Unmet, format!("{gb:.1} GB"))
            }
        }
        _ => (State::Unknown, String::new()),
    }
}

#[derive(Clone, Debug)]
pub struct Eval {
    pub candidate: Candidate,
    pub facts: Facts,
    pub checks: Vec<Check>,
}

impl Eval {
    /// A Required criterion the evidence contradicts.
    pub fn excluded(&self) -> bool {
        self.checks
            .iter()
            .any(|c| c.required && c.state == State::Unmet)
    }
    /// A Required criterion nothing confirmed yet.
    pub fn pending(&self) -> bool {
        self.checks
            .iter()
            .any(|c| c.required && c.state == State::Unknown)
    }
    /// May be recommended: every requirement met by the evidence.
    pub fn eligible(&self) -> bool {
        !self.excluded() && !self.pending()
    }
    fn preferred_met(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| !c.required && c.state.ok())
            .count()
    }
    /// What can be seen and heard, best first: the title's own language over a dub, then
    /// resolution, HDR kind, source and a bitrate that isn't starved.
    fn quality(&self) -> (u8, u8, u8, u8, u8) {
        let f = &self.facts;
        let hdr = if f.hdr.starts_with("Dolby Vision") {
            3
        } else if f.hdr == "HDR10+" {
            2
        } else {
            u8::from(!f.hdr.is_empty())
        };
        (
            u8::from(!f.dub),
            res_rank(&f.res),
            hdr,
            source_rank(&words(&self.candidate.release)),
            u8::from(!starved(f)),
        )
    }
    pub fn size(&self) -> u64 {
        self.candidate.release.size_bytes
    }
    /// "4K Dolby Vision WEB-DL"
    pub fn describe(&self) -> String {
        let f = &self.facts;
        let hdr = if f.hdr == "HDR" {
            "HDR".to_string()
        } else {
            f.hdr.split(' ').take(2).collect::<Vec<_>>().join(" ")
        };
        [f.res.as_str(), hdr.as_str(), f.source]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn to_json(&self) -> Value {
        self.with_labels(None)
    }

    /// Merge model suggestions before serialization. File probes take precedence.
    pub fn with_labels(&self, meta: Option<&super::AiReleaseMeta>) -> Value {
        let mut o = self.candidate.release.to_json();
        let f = &self.facts;
        let mut fx = Value::obj();
        fx.push_nonempty("res", &f.res);
        fx.push_nonempty("hdr", &f.hdr);
        fx.push_nonempty("source", f.source);
        if let Some(b) = f.mbps {
            fx.push("mbps", (b * 10.0).round() / 10.0);
            fx.push("mbps_from", if f.probed { "file" } else { "size" });
        }
        if let Some((w, h)) = f.frame {
            fx.push("w", w as i64);
            fx.push("h", h as i64);
        }
        if !f.languages.is_empty() {
            fx.push("languages", crate::json::to_value(&f.languages));
        }
        if let Some(m) = &self.candidate.media {
            for k in ["audio", "vcodec", "fps", "dur", "tracks", "subs"] {
                fx.push_some(k, m.get(k).cloned());
            }
        }
        if let Some(s) = self.candidate.spot {
            fx.push(
                "spot",
                crate::jobj! { "ratio" => s.ratio, "at" => s.at as i64 },
            );
        }
        fx.push("probed", f.probed);
        if f.dub {
            fx.push("dub", true);
        }
        fx.push("starved", starved(f));
        let excluded = self.excluded() || meta.is_some_and(|m| m.exclude);
        if let Some(m) = meta {
            o.push_nonempty("pick", &m.pick);
            o.push_nonempty("summary", &m.summary);
            o.push_nonempty("warn", &m.warn);
            if !m.diff.is_empty() {
                o.push("diff", crate::json::to_value(&m.diff));
            }
            if m.imax {
                o.push("imax", true);
            }
            if !f.probed || f.source.is_empty() {
                fx.push_nonempty("source", &m.source);
            }
            if !f.probed {
                fx.push_nonempty("hdr", &m.hdr);
                fx.push_nonempty("audio", &m.audio);
                if !m.languages.is_empty() {
                    fx.push("languages", crate::json::to_value(&m.languages));
                }
                if m.dub {
                    fx.push("dub", true);
                }
            }
        }
        o.push("facts", fx);
        o.push("checks", crate::json::to_value(&self.checks));
        o.push(
            "label",
            meta.filter(|m| !m.label.is_empty())
                .map_or_else(|| self.describe(), |m| m.label.clone()),
        );
        o.push("eligible", !excluded && self.eligible());
        o.push("excluded", excluded);
        o
    }
}

pub fn evaluate(c: Candidate, prefs: &Prefs, title: &TitleFacts) -> Eval {
    let facts = facts_of(&c, title);
    let mut checks = Vec::new();
    for (key, _) in CRITERIA {
        let Some(r) = prefs.rules.get(*key) else {
            continue;
        };
        if r.value == "any" {
            continue;
        }
        let (state, note) = check_one(key, r, &c, &facts, title);
        checks.push(Check {
            key,
            label: label_of(key, r),
            required: r.required,
            state,
            note,
        });
    }
    Eval {
        candidate: c,
        facts,
        checks,
    }
}

/// Best first: eligible, then waiting on a check, then excluded; within each, instantly
/// available, most preferences met, perceptible quality, then the smaller file.
pub fn rank(list: &mut [Eval]) {
    list.sort_by(|a, b| {
        let group = |e: &Eval| {
            if e.eligible() {
                0
            } else if !e.excluded() {
                1
            } else {
                2
            }
        };
        group(a)
            .cmp(&group(b))
            .then_with(|| b.candidate.release.cached.cmp(&a.candidate.release.cached))
            .then_with(|| b.preferred_met().cmp(&a.preferred_met()))
            .then_with(|| b.quality().cmp(&a.quality()))
            .then_with(|| {
                // Unknown sizes after known ones.
                let s = |e: &Eval| if e.size() == 0 { u64::MAX } else { e.size() };
                s(a).cmp(&s(b))
            })
            .then_with(|| {
                b.candidate
                    .release
                    .seeders
                    .cmp(&a.candidate.release.seeders)
            })
    });
}

/// Which ranked releases to probe: up to `PROBE_MAX` cached, unprobed and not excluded,
/// best first. Chosen after ranking, so probing confirms the likely choice.
pub fn probe_plan(ranked: &[Eval], already: &dyn Fn(&str) -> bool) -> Vec<String> {
    ranked
        .iter()
        .filter(|e| !e.excluded() && e.candidate.release.cached && e.candidate.media.is_none())
        .filter(|e| !already(&e.candidate.release.hash))
        .take(PROBE_MAX)
        .map(|e| e.candidate.release.hash.clone())
        .collect()
}

fn gb(b: u64) -> String {
    let g = b as f64 / 1e9;
    if g >= 10.0 {
        format!("{g:.0} GB")
    } else {
        format!("{g:.1} GB")
    }
}

/// The recommendation, best first, with one reason of at most `REASON_MAX` characters; or
/// `None` and the reason nothing qualifies.
pub fn recommend(ranked: &[Eval]) -> (Option<usize>, String) {
    if ranked.is_empty() {
        return (None, "No releases found.".into());
    }
    let Some(i) = ranked.iter().position(Eval::eligible) else {
        // Name the requirements that stopped the most releases.
        let mut why: Vec<(String, usize)> = Vec::new();
        for e in ranked {
            for c in e.checks.iter().filter(|c| c.required && !c.state.ok()) {
                match why.iter_mut().find(|(l, _)| *l == c.label) {
                    Some(x) => x.1 += 1,
                    None => why.push((c.label.clone(), 1)),
                }
            }
        }
        why.sort_by_key(|w| std::cmp::Reverse(w.1));
        let names: Vec<String> = why.into_iter().map(|(l, _)| l).take(3).collect();
        let pending = ranked.iter().any(|e| e.pending() && !e.excluded());
        let text = if pending {
            format!(
                "Nothing confirmed for {}. Check the releases or change requirements.",
                names.join(", ")
            )
        } else {
            format!("No release meets {}.", names.join(", "))
        };
        return (None, cap(&text, REASON_MAX));
    };
    let e = &ranked[i];
    let mut parts: Vec<String> = Vec::new();
    let mut what = e.describe();
    if what.is_empty() {
        what = "Best match".into();
    }
    if e.candidate.release.cached {
        what.push_str(", instant");
    }
    parts.push(what);
    let met: Vec<&Check> = e.checks.iter().filter(|c| c.state.ok()).collect();
    let missed: Vec<&Check> = e
        .checks
        .iter()
        .filter(|c| !c.required && !c.state.ok())
        .collect();
    if let Some(c) = missed.first() {
        parts.push(format!("{} not confirmed", c.label));
    } else if !met.is_empty() {
        let confirmed = met.iter().any(|c| c.state == State::Confirmed);
        let labels: Vec<&str> = met.iter().map(|c| c.label.as_str()).take(2).collect();
        parts.push(format!(
            "{} {}",
            labels.join(" and "),
            if confirmed { "confirmed" } else { "by label" }
        ));
    }
    // What was given up, or saved, against the next copy of higher or equal quality.
    let better = ranked
        .iter()
        .find(|o| !std::ptr::eq(*o, e) && o.quality() > e.quality());
    if let Some(o) = better {
        if o.excluded() {
            if let Some(c) = o
                .checks
                .iter()
                .find(|c| c.required && c.state == State::Unmet)
            {
                parts.push(format!("Higher quality fails {}", c.label));
            }
        } else if !o.candidate.release.cached && e.candidate.release.cached {
            parts.push(format!("{} is not instant", o.describe()));
        }
    } else if let Some(o) = ranked.iter().find(|o| {
        !std::ptr::eq(*o, e) && o.quality() == e.quality() && o.size() > e.size() && e.size() > 0
    }) {
        parts.push(format!(
            "{} smaller than a similar copy",
            gb(o.size() - e.size())
        ));
    }
    if starved(&e.facts) {
        parts.push("Low bitrate".into());
    }
    // Add pieces while they fit, then cap whatever remains.
    let mut text = String::new();
    for p in parts {
        let next = if text.is_empty() {
            p.clone()
        } else {
            format!("{text}. {p}")
        };
        if next.chars().count() > REASON_MAX - 1 && !text.is_empty() {
            break;
        }
        text = next;
    }
    (Some(i), cap(&format!("{text}."), REASON_MAX))
}
