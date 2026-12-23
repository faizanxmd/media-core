//! What each release is, how it meets the preferences, and which is best.
//!
//! What was seen in the file counts before what its name says. A Required criterion that
//! isn't met excludes a release; one that nobody could confirm keeps it from being
//! recommended. Among the rest, what is ready at TorBox comes first, then the most
//! preferences met, then what can be seen and heard, then the smaller file.

use crate::choosing::index::{sharpness, Release, GB};
use crate::choosing::looking::Look;
use crate::choosing::preferences::{Prefs, Rule, CRITERIA};
use shared::json::Value;
use std::cmp::Reverse;

/// What the catalog says of the title itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Title {
    /// Its original language in English ("English", "Spanish"), "" when not known.
    pub language: String,
    /// In minutes, 0 when not known.
    pub runtime: i64,
}

/// Whether a release has something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The file itself shows it.
    Confirmed,
    /// Its name says so; the file wasn't read or doesn't say.
    Labelled,
    Unmet,
    /// Nothing says either way.
    Unknown,
}

/// One criterion, tried on one release.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub key: &'static str,
    pub label: String,
    pub required: bool,
    pub state: State,
    /// What was seen, e.g. "Labelled IMAX, 2.40:1 frame".
    pub note: String,
}

/// A release, and what became known of it.
#[derive(Clone, Debug)]
pub struct Judged {
    pub release: Release,
    /// None until somebody looked into it.
    pub look: Option<Look>,
    pub facts: Facts,
    pub checks: Vec<Check>,
}

/// What a release is, as far as anybody can tell.
#[derive(Clone, Debug)]
pub struct Facts {
    name: Name,
    pub res: String,
    /// "Dolby Vision", "HDR10+", "HDR10", "HLG", "HDR", or "" (SDR or unknown).
    pub hdr: String,
    /// "remux", "WEB-DL", … and how good that is, up to 4.
    source: (&'static str, u8),
    pub mbps: Option<f64>,
    /// The frame's width and height, by the file.
    pub frame: Option<(u32, u32)>,
    pub languages: Vec<String>,
    /// The file itself says those languages, not only its name.
    languages_seen: bool,
    /// What the file says of its sound, in lower case.
    sound: Vec<String>,
    pub probed: bool,
    /// The only sound named is in another language than the title's own.
    pub dub: bool,
}

/// The words of a release's name, in lower case with one space around each.
#[derive(Clone, Debug)]
struct Name(String);

impl Name {
    fn of(r: &Release) -> Name {
        let text = format!("{} {}", r.title, r.filename).to_ascii_lowercase();
        let words = text.split(|c: char| !c.is_ascii_alphanumeric() && c != '+');
        let words: Vec<&str> = words.filter(|w| !w.is_empty()).collect();
        Name(format!(" {} ", words.join(" ")))
    }

    fn has(&self, any: &[&str]) -> bool {
        any.iter()
            .any(|words| self.0.contains(&format!(" {words} ")))
    }

    fn languages(&self) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for word in self.0.split_whitespace() {
            let tag = LANGUAGE_TAGS.iter().find(|(_, tags)| tags.contains(&word));
            if let Some((language, _)) = tag {
                if !found.iter().any(|l| l == language) {
                    found.push(language.to_string());
                }
            }
        }
        found
    }

    fn in_many_languages(&self) -> bool {
        self.has(&["multi", "dual"])
    }
}

/// How release names tell their languages.
const LANGUAGE_TAGS: &[(&str, &[&str])] = &[
    ("English", &["eng", "english"]),
    ("Hindi", &["hin", "hindi"]),
    ("Spanish", &["spa", "spanish", "esp", "latino"]),
    ("French", &["fre", "fra", "french", "vff", "truefrench"]),
    ("German", &["ger", "german", "deu"]),
    ("Italian", &["ita", "italian"]),
    ("Russian", &["rus", "russian"]),
    ("Japanese", &["jpn", "japanese"]),
    ("Korean", &["kor", "korean"]),
    ("Chinese", &["chi", "chinese"]),
    ("Portuguese", &["por", "portuguese"]),
    ("Tamil", &["tam", "tamil"]),
    ("Telugu", &["tel", "telugu"]),
    ("Arabic", &["ara", "arabic"]),
    ("Polish", &["pol", "polish"]),
    ("Ukrainian", &["ukr", "ukrainian"]),
    ("Turkish", &["tur", "turkish"]),
    ("Dutch", &["dutch", "nld"]),
];

const DOLBY_VISION: &[&str] = &["dv", "dovi", "dolby vision"];
const OPEN_MATTE: &[&str] = &["open matte", "openmatte"];
const LOSSLESS: &[&str] = &[
    "truehd",
    "dts hd ma",
    "dts hd",
    "dtsx",
    "dts x",
    "flac",
    "lpcm",
];
const LOSSY: &[&str] = &["ddp", "dd+", "eac3", "aac", "ac3", "dd5 1", "ddp5 1"];

/// Where a release was made from, and how good that is.
fn source(name: &Name) -> (&'static str, u8) {
    match () {
        _ if name.has(&["remux", "bdremux"]) => ("remux", 4),
        _ if name.has(&["web dl", "webdl"]) => ("WEB-DL", 3),
        _ if name.has(&["webrip"]) => ("WEBRip", 2),
        _ if name.has(&["bluray", "blu ray", "bdrip", "brrip"]) => ("Blu-ray", 3),
        _ if name.has(&["hdtv"]) => ("HDTV", 1),
        _ if name.has(&["dvdrip", "dvd", "sdtv", "scr"]) => ("", 1),
        _ => ("", 2),
    }
}

fn hdr_by_name(name: &Name) -> &'static str {
    match () {
        _ if name.has(DOLBY_VISION) => "Dolby Vision",
        _ if name.has(&["hdr10+"]) => "HDR10+",
        _ if name.has(&["hdr10"]) => "HDR10",
        _ if name.has(&["hdr"]) => "HDR",
        _ => "",
    }
}

impl Facts {
    fn of(r: &Release, media: Option<&Value>, title: &Title) -> Facts {
        let name = Name::of(r);
        let seen = |k: &str| media.map(|m| m.n(k)).filter(|&n| n > 0.0);
        let by_size = (title.runtime > 0 && r.size_bytes > 0)
            .then(|| r.size_bytes as f64 * 8.0 / (title.runtime as f64 * 60.0) / 1e6);
        let res = media.map(|m| m.s("res")).filter(|res| !res.is_empty());
        let tracks = media.and_then(|m| m.get("tracks")).map(Value::arr);
        let tracks: Vec<&str> = tracks
            .unwrap_or_default()
            .iter()
            .filter_map(Value::str)
            .collect();
        // A track is written "DD+ 5.1 · English".
        let spoken = tracks
            .iter()
            .filter_map(|t| Some(t.rsplit_once(" · ")?.1.to_string()));
        let mut languages: Vec<String> = spoken.collect();
        let languages_seen = !languages.is_empty();
        if !languages_seen {
            languages = name.languages();
        }
        let sound = tracks.into_iter().chain(media.map(|m| m.s("audio")));
        let named_all = media.is_some() || !name.in_many_languages();
        Facts {
            res: res.unwrap_or(&r.resolution).into(),
            hdr: media.map_or(hdr_by_name(&name), |m| m.s("hdr")).into(),
            source: source(&name),
            mbps: seen("mbps").or(by_size),
            frame: seen("w").zip(seen("h")).map(|(w, h)| (w as u32, h as u32)),
            dub: named_all
                && !title.language.is_empty()
                && !languages.is_empty()
                && !languages.contains(&title.language),
            languages,
            languages_seen,
            sound: sound
                .map(str::to_lowercase)
                .filter(|s| !s.is_empty())
                .collect(),
            probed: media.is_some(),
            name,
        }
    }

    /// Too few bits for its size of picture to look good.
    pub fn starved(&self) -> bool {
        let least = match sharpness(&self.res) {
            4 => 6.0,
            3 => 2.5,
            2 => 1.2,
            _ => 0.0,
        };
        self.mbps.is_some_and(|mbps| mbps < least)
    }
}

/// Whether a release has what one criterion asks, and what was seen.
type Verdict = (State, String);

fn check(key: &str, rule: &Rule, j: &Judged, title: &Title) -> Verdict {
    match key {
        "framing" => framing(rule, j),
        "picture" => picture(&rule.value, j),
        "hdr" => hdr(&rule.value, &j.facts),
        "language" => match rule.value.as_str() {
            "english" => language("English", &j.facts, title),
            "original" => language(&title.language, &j.facts, title),
            _ => language(&rule.param, &j.facts, title),
        },
        "audio" => sound(&rule.value, &j.facts),
        _ => size(&rule.param, &j.release),
    }
}

/// A name can claim IMAX or open matte. The frame can only prove it wrong: a wide one has no
/// room for the taller picture.
fn framing(rule: &Rule, j: &Judged) -> Verdict {
    let name = &j.facts.name;
    let (imax, open_matte) = (name.has(&["imax"]), name.has(OPEN_MATTE));
    let shape = j.facts.frame.map(|(w, h)| w as f64 / h as f64);
    let (claimed, what) = match rule.value.as_str() {
        "original" if imax || open_matte => {
            return (State::Unmet, "Labelled expanded framing".into());
        }
        "original" => return (State::Labelled, "No expanded-framing label".into()),
        "ratio" => return ratio(rule.param.parse().unwrap_or(0.0), shape),
        "imax" => (imax, "IMAX"),
        _ => (open_matte, "open matte"),
    };
    let spot = j.look.as_ref().and_then(|l| l.spot);
    match (claimed, shape, spot) {
        (false, ..) => (State::Unmet, format!("Not labelled {what}")),
        (_, Some(x), _) if x > 2.0 => (State::Unmet, format!("Labelled {what}, {x:.2}:1 frame")),
        (.., Some(s)) => {
            let seen = format!("Labelled {what}, one frame {:.2}:1", s.ratio);
            (State::Labelled, seen)
        }
        _ => (State::Labelled, format!("Labelled {what}")),
    }
}

fn ratio(wanted: f64, shape: Option<f64>) -> Verdict {
    match shape {
        None => (State::Unknown, "Frame not read".into()),
        Some(x) if (x - wanted).abs() < 0.04 => (State::Confirmed, format!("{x:.2}:1 frame")),
        Some(x) if x > wanted => (State::Unmet, format!("{x:.2}:1 frame")),
        // It may have black bars inside a taller frame.
        Some(x) => {
            let seen = format!("{x:.2}:1 frame, picture not measured");
            (State::Unknown, seen)
        }
    }
}

fn picture(wanted: &str, j: &Judged) -> Verdict {
    let f = &j.facts;
    if wanted == "disc" {
        return match f.source {
            ("remux", _) => (State::Labelled, "Labelled remux".into()),
            ("", _) => (State::Unknown, "Source not stated".into()),
            (other, _) => (State::Unmet, other.into()),
        };
    }
    let wanted = if wanted == "4k" { "4K" } else { "1080p" };
    match (f.res.as_str(), f.probed) {
        ("", _) => (State::Unknown, "Resolution not stated".into()),
        (res, true) if res == wanted => (State::Confirmed, format!("{res} file")),
        (res, false) if res == wanted => (State::Labelled, format!("Labelled {res}")),
        (res, true) if j.release.resolution == wanted => {
            (State::Unmet, format!("Labelled {wanted}, file is {res}"))
        }
        (res, _) => (State::Unmet, res.into()),
    }
}

fn hdr(wanted: &str, f: &Facts) -> Verdict {
    let it = f.hdr.as_str();
    let dolby_vision = it.starts_with("Dolby Vision");
    let met = match wanted {
        "hdr" => !it.is_empty(),
        "dv" => dolby_vision,
        // All Dolby Vision but profile 5 has an HDR10 picture in it.
        "hdr10" => {
            it.starts_with("HDR10")
                || (dolby_vision && !it.ends_with(" 5"))
                || (!f.probed && (it == "HDR" || f.name.has(&["hdr10"])))
        }
        _ => it.is_empty(),
    };
    let shown = if it.is_empty() { "SDR" } else { it };
    match (met, f.probed) {
        (true, true) => (State::Confirmed, shown.into()),
        (false, true) => (State::Unmet, shown.into()),
        // Names hardly ever say SDR.
        _ if it.is_empty() => (State::Unknown, "No HDR label".into()),
        (true, false) => (State::Labelled, format!("Labelled {shown}")),
        (false, false) => (State::Unmet, format!("Labelled {shown}")),
    }
}

fn language(wanted: &str, f: &Facts, title: &Title) -> Verdict {
    if wanted.is_empty() {
        return (State::Unknown, "Original language not known".into());
    }
    let listed = f.languages.join(", ");
    let there = f.languages.iter().any(|l| l.eq_ignore_ascii_case(wanted));
    let more = f.name.in_many_languages();
    match (there, f.languages_seen) {
        (true, true) => (State::Confirmed, format!("{wanted} track")),
        (false, true) => (State::Unmet, format!("Tracks: {listed}")),
        (true, false) => (State::Labelled, format!("Labelled {wanted}")),
        _ if more => (State::Unknown, format!("{wanted} not confirmed")),
        // Names often list only a dub, so this waits for the file's own tracks.
        _ if !listed.is_empty() => (State::Unknown, format!("Labelled {listed} only")),
        // They don't say when a film is in its own language.
        _ if title.language.eq_ignore_ascii_case(wanted) => {
            let why = format!("{wanted} by default, not named");
            (State::Labelled, why)
        }
        _ => (State::Unknown, format!("{wanted} not confirmed")),
    }
}

fn sound(wanted: &str, f: &Facts) -> Verdict {
    const ATMOS: (&str, &[&str], &[&str]) = ("Atmos", &["atmos"], &["atmos"]);
    const NO_LOSS: (&str, &[&str], &[&str]) = (
        "Lossless",
        &["truehd", "dts-hd ma", "dts:x", "flac", "pcm"],
        LOSSLESS,
    );
    let (what, in_file, in_name) = if wanted == "atmos" { ATMOS } else { NO_LOSS };
    if !f.sound.is_empty() {
        let is = |track: &String| in_file.iter().any(|k| track.contains(k));
        return match f.sound.iter().any(is) {
            true => (State::Confirmed, format!("{what} track")),
            false => (State::Unmet, "No such track".into()),
        };
    }
    if f.name.has(in_name) {
        (State::Labelled, format!("Labelled {what}"))
    } else if wanted == "lossless" && f.name.has(LOSSY) {
        (State::Unmet, "Labelled lossy audio".into())
    } else {
        (State::Unknown, format!("{what} not confirmed"))
    }
}

fn size(most_gb: &str, r: &Release) -> Verdict {
    let gb = r.size_bytes as f64 / GB as f64;
    let most: f64 = most_gb.parse().unwrap_or(0.0);
    match r.size_bytes {
        0 => (State::Unknown, "Size not stated".into()),
        _ if gb <= most => (State::Confirmed, format!("{gb:.1} GB")),
        _ => (State::Unmet, format!("{gb:.1} GB")),
    }
}

/// What a rule is called on the page.
fn label(key: &str, rule: &Rule) -> String {
    let label = match (key, rule.value.as_str()) {
        ("framing", "original") => "Original framing",
        ("framing", "imax") => "Expanded IMAX",
        ("framing", "open_matte") => "Open matte",
        ("framing", _) => return format!("{}:1 framing", rule.param),
        ("picture", "4k") => "4K",
        ("picture", "disc") => "Disc quality",
        ("hdr", "hdr") => "HDR",
        ("hdr", "dv") => "Dolby Vision",
        ("hdr", "hdr10") => "HDR10",
        ("hdr", "sdr") => "SDR",
        ("language", "english") => "English audio",
        ("language", "original") => "Original-language audio",
        ("language", _) => return format!("{} audio", rule.param),
        ("audio", "lossless") => "Lossless audio",
        ("audio", "atmos") => "Atmos",
        ("size", _) => return format!("Under {} GB", rule.param),
        (_, value) => value,
    };
    label.into()
}

pub fn judge(release: Release, look: Option<Look>, prefs: &Prefs, title: &Title) -> Judged {
    let media = look.as_ref().and_then(|l| l.media.as_ref());
    let mut j = Judged {
        facts: Facts::of(&release, media, title),
        checks: vec![],
        release,
        look,
    };
    for (key, _) in CRITERIA {
        if let Some(rule) = prefs.rules.get(*key).filter(|r| r.value != "any") {
            let (state, note) = check(key, rule, &j, title);
            j.checks.push(Check {
                key,
                label: label(key, rule),
                required: rule.required,
                state,
                note,
            });
        }
    }
    j
}

/// Best first.
pub fn rank(releases: &mut [Judged]) {
    releases.sort_by_cached_key(|j| {
        let r = &j.release;
        let place = (j.excluded(), !j.eligible(), !r.cached);
        // One whose size isn't known comes after those whose size is.
        let size = Some(r.size_bytes).filter(|&s| s > 0).unwrap_or(u64::MAX);
        let good = Reverse((j.preferences_met(), j.quality()));
        (place, good, size, Reverse(r.seeders))
    });
}

impl Check {
    pub fn met(&self) -> bool {
        matches!(self.state, State::Confirmed | State::Labelled)
    }

    fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("key", self.key);
        o.push("label", self.label.as_str());
        o.push("required", self.required);
        let state = match self.state {
            State::Confirmed => "confirmed",
            State::Labelled => "labelled",
            State::Unmet => "unmet",
            State::Unknown => "unknown",
        };
        o.push("state", state);
        o.push("note", self.note.as_str());
        o
    }
}

impl Judged {
    fn requirement_is(&self, state: State) -> bool {
        self.checks.iter().any(|c| c.required && c.state == state)
    }

    /// It fails something required.
    pub fn excluded(&self) -> bool {
        self.requirement_is(State::Unmet)
    }

    /// Nobody knows yet whether it has all that is required.
    pub fn pending(&self) -> bool {
        self.requirement_is(State::Unknown)
    }

    /// It may be recommended.
    pub fn eligible(&self) -> bool {
        !self.excluded() && !self.pending()
    }

    fn preferences_met(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| !c.required && c.met())
            .count()
    }

    /// What can be seen and heard, the most important first: the title's own language over a
    /// dub, then sharpness, the kind of HDR, the source, and enough bits for all that.
    pub fn quality(&self) -> (bool, u8, u8, u8, bool) {
        let f = &self.facts;
        let hdr = match f.hdr.as_str() {
            "" => 0,
            "HDR10+" => 2,
            dolby if dolby.starts_with("Dolby Vision") => 3,
            _ => 1,
        };
        (!f.dub, sharpness(&f.res), hdr, f.source.1, !f.starved())
    }

    /// "4K Dolby Vision WEB-DL"
    pub fn describe(&self) -> String {
        let f = &self.facts;
        // Without the profile's number.
        let hdr = f.hdr.split(' ').take(2);
        let words = [f.res.as_str()].into_iter().chain(hdr).chain([f.source.0]);
        words
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn to_json(&self) -> Value {
        let mut o = self.release.to_json();
        o.push("facts", self.facts_json());
        let checks = self.checks.iter().map(Check::to_json);
        o.push("checks", checks.collect::<Vec<_>>());
        o.push("label", self.describe());
        o.push("eligible", self.eligible());
        o.push("excluded", self.excluded());
        o
    }

    fn facts_json(&self) -> Value {
        let (f, look) = (&self.facts, self.look.as_ref());
        let mut o = Value::obj();
        for (name, text) in [("res", &*f.res), ("hdr", &*f.hdr), ("source", f.source.0)] {
            if !text.is_empty() {
                o.push(name, text);
            }
        }
        if let Some(mbps) = f.mbps {
            o.push("mbps", (mbps * 10.0).round() / 10.0);
            o.push("mbps_from", if f.probed { "file" } else { "size" });
        }
        if let Some((w, h)) = f.frame {
            o.push("w", w as i64);
            o.push("h", h as i64);
        }
        if !f.languages.is_empty() {
            o.push("languages", list(&f.languages));
        }
        if let Some(media) = look.and_then(|l| l.media.as_ref()) {
            for name in ["audio", "vcodec", "fps", "dur", "tracks", "subs"] {
                if let Some(v) = media.get(name) {
                    o.push(name, v.clone());
                }
            }
        }
        if let Some(s) = look.and_then(|l| l.spot) {
            let mut spot = Value::obj();
            spot.push("ratio", s.ratio);
            spot.push("at", s.at as i64);
            o.push("spot", spot);
        }
        o.push("probed", f.probed);
        if f.dub {
            o.push("dub", true);
        }
        o.push("starved", f.starved());
        o
    }
}

pub fn list(texts: &[String]) -> Vec<Value> {
    texts.iter().map(|t| Value::from(t.as_str())).collect()
}
