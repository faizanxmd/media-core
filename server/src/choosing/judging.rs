//! What each release is, how it meets the preferences, and which is best.
//!
//! What was seen in the file counts before what its name says. A Required criterion that
//! isn't met excludes a release; one that nobody could confirm keeps it from being
//! recommended. Among the rest, what is ready at TorBox comes first, then the most
//! preferences met, then what can be seen and heard, then the smaller file. When somebody
//! asks for the smallest or the largest, the size decides before all that.

use crate::choosing::index::{sharpness, Release, GB};
use crate::choosing::looking::Look;
use crate::choosing::wishes::{Order, Term, Wish};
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
    /// The file itself says so; else it is worked out from the size.
    mbps_seen: bool,
    /// The frame's width and height, by the file.
    pub frame: Option<(u32, u32)>,
    /// Display aspect ratio, accounting for non-square pixels.
    pub dar: Option<f64>,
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

    /// "2160p.WEB.H265": after the resolution, or it may be in the film's name.
    fn only_says_web(&self) -> bool {
        let words = self.0.split_whitespace();
        let resolution = |w: &&str| !matches!(*w, "2160p" | "1080p" | "720p" | "480p");
        words.skip_while(resolution).any(|w| w == "web")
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
        _ if name.has(&["webrip", "web rip"]) => ("WEBRip", 2),
        _ if name.has(&["bluray", "blu ray", "bdrip", "brrip"]) => ("Blu-ray", 3),
        _ if name.only_says_web() => ("WEB-DL", 3),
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
            mbps_seen: seen("mbps").is_some(),
            dar: seen("dar"),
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

    /// Its picture was made larger than it was.
    fn upscaled(&self) -> bool {
        self.name.has(&["upscaled", "upscale", "ai upscale"])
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

/// How a wish is met: by the best of its terms, or by having none of them.
fn check(wish: &Wish, j: &Judged, title: &Title) -> Verdict {
    let verdicts = wish.terms.iter().map(|term| match wish.refused {
        true => without(term, j, title),
        false => has(term, j, title),
    });
    let how_well = |(state, _): &Verdict| match state {
        State::Unmet => 0,
        State::Unknown => 1,
        State::Labelled => 2,
        State::Confirmed => 3,
    };
    let verdict = match wish.refused {
        true => verdicts.min_by_key(how_well),
        // The first of the best.
        false => verdicts.rev().max_by_key(how_well),
    };
    verdict.unwrap_or((State::Unknown, String::new()))
}

fn has(term: &Term, j: &Judged, title: &Title) -> Verdict {
    let (f, r) = (&j.facts, &j.release);
    match term {
        Term::Imax | Term::OpenMatte | Term::OriginalFraming | Term::Ratio(_) => framing(term, j),
        Term::Extended | Term::DirectorsCut | Term::Theatrical => edition(term, &f.name),
        Term::Resolution(wanted) => resolution(wanted, j),
        Term::Remux | Term::BluRay | Term::WebDl => made_from(term, f),
        Term::Hdr | Term::DolbyVision | Term::Hdr10 | Term::Sdr => hdr(term, f),
        Term::Spoken(wanted) => language(wanted, f, title),
        Term::SpokenOriginal => language(&title.language, f, title),
        Term::Lossless => sound(false, f),
        Term::Atmos => sound(true, f),
        Term::MaxGb(most) => size(r, |gb| gb <= *most),
        Term::MinGb(least) => size(r, |gb| gb >= *least),
        Term::MaxMbps(most) => bitrate(f, *most, |mbps| mbps <= *most),
        Term::MinMbps(least) => bitrate(f, *least, |mbps| mbps >= *least),
    }
}

/// Whether a release is free of something. Names say what there is, not what there isn't, so
/// a name that doesn't mention it will do, unless it leaves that open.
fn without(term: &Term, j: &Judged, title: &Title) -> Verdict {
    let f = &j.facts;
    let (state, note) = match term {
        // Most Dolby Vision has an HDR10 picture in it, but "no HDR10" isn't about that.
        Term::Hdr10 if f.hdr.starts_with("Dolby Vision") => (State::Unmet, f.hdr.clone()),
        // This is about where it was made from, and a WEBRip is from the web too.
        Term::WebDl if f.source.0 == "WEBRip" => (State::Labelled, f.source.0.into()),
        _ => has(term, j, title),
    };
    let left_open = match term {
        Term::Resolution(_) => true,
        Term::Spoken(_) | Term::SpokenOriginal => {
            wanted_language(term, title).is_empty()
                || (!f.languages_seen && f.name.in_many_languages())
        }
        _ => false,
    };
    let in_file = f.probed && !matches!(term.key(), "edition" | "framing");
    match state {
        State::Confirmed | State::Labelled => (State::Unmet, note),
        State::Unknown if left_open => (State::Unknown, note),
        State::Unmet if in_file && !matches!(term, Term::Remux | Term::BluRay | Term::WebDl) => {
            (State::Confirmed, note)
        }
        _ => (State::Labelled, note),
    }
}

fn wanted_language<'a>(term: &'a Term, title: &'a Title) -> &'a str {
    match term {
        Term::Spoken(language) => language,
        _ => &title.language,
    }
}

/// A name can claim IMAX or open matte. The frame can only prove it wrong: a wide one has no
/// room for the taller picture.
fn framing(wanted: &Term, j: &Judged) -> Verdict {
    let name = &j.facts.name;
    let (imax, open_matte) = (name.has(&["imax"]), name.has(OPEN_MATTE));
    let shape = j
        .facts
        .dar
        .or_else(|| j.facts.frame.map(|(w, h)| w as f64 / h as f64));
    let (claimed, what) = match wanted {
        Term::OriginalFraming if imax || open_matte => {
            return (State::Unmet, "Labelled expanded framing".into());
        }
        Term::OriginalFraming => return (State::Labelled, "No expanded-framing label".into()),
        Term::Ratio(wanted) => return ratio(*wanted, shape),
        Term::Imax => (imax, "IMAX"),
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

/// Which cut it is, by its name: files don't say.
fn edition(wanted: &Term, name: &Name) -> Verdict {
    let extended = name.has(&["extended"]);
    let directors = name.has(&["directors cut", "director s cut"]);
    let other = name.has(&["uncut", "unrated", "final cut", "special edition"]);
    let (there, what) = match wanted {
        Term::Extended => (extended, "extended"),
        Term::DirectorsCut => (directors, "director's cut"),
        _ if name.has(&["theatrical"]) => (true, "theatrical"),
        _ if extended || directors || other => {
            return (State::Unmet, "Labelled another cut".into());
        }
        // Names hardly ever say so.
        _ => return (State::Labelled, "No other cut named".into()),
    };
    if there {
        (State::Labelled, format!("Labelled {what}"))
    } else {
        (State::Unmet, format!("Not labelled {what}"))
    }
}

fn resolution(wanted: &str, j: &Judged) -> Verdict {
    let f = &j.facts;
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

/// What it was made from. A remux is from a Blu-ray too.
fn made_from(wanted: &Term, f: &Facts) -> Verdict {
    let it = f.source.0;
    let met = match wanted {
        Term::Remux => it == "remux",
        Term::BluRay => matches!(it, "remux" | "Blu-ray"),
        _ => it == "WEB-DL",
    };
    match it {
        "" => (State::Unknown, "Source not stated".into()),
        _ if met => (State::Labelled, format!("Labelled {it}")),
        _ => (State::Unmet, it.into()),
    }
}

fn hdr(wanted: &Term, f: &Facts) -> Verdict {
    let it = f.hdr.as_str();
    let dolby_vision = it.starts_with("Dolby Vision");
    let met = match wanted {
        Term::Hdr => !it.is_empty(),
        Term::DolbyVision => dolby_vision,
        // All Dolby Vision but profile 5 has an HDR10 picture in it.
        Term::Hdr10 => {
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

fn sound(atmos: bool, f: &Facts) -> Verdict {
    const ATMOS: (&str, &[&str], &[&str]) = ("Atmos", &["atmos"], &["atmos"]);
    const NO_LOSS: (&str, &[&str], &[&str]) = (
        "Lossless",
        &["truehd", "dts-hd ma", "dts:x", "flac", "pcm"],
        LOSSLESS,
    );
    let (what, in_file, in_name) = if atmos { ATMOS } else { NO_LOSS };
    if !f.sound.is_empty() {
        let is = |track: &String| in_file.iter().any(|k| track.contains(k));
        return match f.sound.iter().any(is) {
            true => (State::Confirmed, format!("{what} track")),
            false => (State::Unmet, "No such track".into()),
        };
    }
    if f.name.has(in_name) {
        (State::Labelled, format!("Labelled {what}"))
    } else if !atmos && f.name.has(LOSSY) {
        (State::Unmet, "Labelled lossy audio".into())
    } else {
        (State::Unknown, format!("{what} not confirmed"))
    }
}

fn size(r: &Release, will_do: impl Fn(f64) -> bool) -> Verdict {
    let gb = r.size_bytes as f64 / GB as f64;
    match r.size_bytes {
        0 => (State::Unknown, "Size not stated".into()),
        _ if will_do(gb) => (State::Confirmed, format!("{gb:.1} GB")),
        _ => (State::Unmet, format!("{gb:.1} GB")),
    }
}

/// Before the file is read its bitrate is worked out from the size and the film's length,
/// which are rounded: too near the limit, that doesn't decide.
fn bitrate(f: &Facts, limit: f64, will_do: impl Fn(f64) -> bool) -> Verdict {
    let Some(mbps) = f.mbps else {
        return (State::Unknown, "Bitrate not known".into());
    };
    if f.mbps_seen {
        let seen = format!("{mbps:.1} Mb/s");
        return match will_do(mbps) {
            true => (State::Confirmed, seen),
            false => (State::Unmet, seen),
        };
    }
    let about = format!("About {mbps:.1} Mb/s by its size");
    match will_do(mbps) {
        _ if (mbps - limit).abs() < limit * 0.03 => (State::Unknown, about),
        true => (State::Labelled, about),
        false => (State::Unmet, about),
    }
}

pub fn judge(release: Release, look: Option<Look>, wishes: &[Wish], title: &Title) -> Judged {
    let media = look.as_ref().and_then(|l| l.media.as_ref());
    let mut j = Judged {
        facts: Facts::of(&release, media, title),
        checks: vec![],
        release,
        look,
    };
    for wish in wishes {
        let (state, note) = check(wish, &j, title);
        j.checks.push(Check {
            key: wish.key(),
            label: wish.label(),
            required: wish.required,
            state,
            note,
        });
    }
    j
}

/// Best first.
pub fn rank(releases: &mut [Judged], order: Option<Order>) {
    releases.sort_by_cached_key(|j| {
        let r = &j.release;
        // One whose size isn't known comes after those whose size is.
        let size = Some(r.size_bytes).filter(|&s| s > 0).unwrap_or(u64::MAX);
        let by_size = match order {
            None => 0,
            Some(Order::Smallest) => size,
            Some(Order::Largest) => u64::MAX - r.size_bytes,
        };
        let place = (j.excluded(), !j.eligible(), by_size, !r.cached);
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

    pub fn preferences_met(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| !c.required && c.met())
            .count()
    }

    /// What can be seen and heard, the most important first: the title's own language over a
    /// dub and no blown-up picture, then sharpness, the kind of HDR, the source, and enough bits for all that.
    pub fn quality(&self) -> (bool, u8, u8, u8, bool) {
        let f = &self.facts;
        let hdr = match f.hdr.as_str() {
            "" => 0,
            "HDR10+" => 2,
            dolby if dolby.starts_with("Dolby Vision") => 3,
            _ => 1,
        };
        (
            !f.dub && !f.upscaled(),
            sharpness(&f.res),
            hdr,
            f.source.1,
            !f.starved(),
        )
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
            o.push("mbps_from", if f.mbps_seen { "file" } else { "size" });
        }
        if let Some((w, h)) = f.frame {
            o.push("w", w as i64);
            o.push("h", h as i64);
        }
        if let Some(dar) = f.dar {
            o.push("dar", dar);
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
