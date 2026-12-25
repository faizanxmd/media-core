//! The releases there are of a film or an episode, by a public index (Torrentio).

use crate::library::folder::{ext, VIDEO_EXT};
use crate::torbox::account::Account;
use crate::web;
use shared::json::Value;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TORRENTIO: &str = "https://torrentio.strem.fun";
/// How long a search is remembered.
const REMEMBERED: Duration = Duration::from_secs(600);
/// The most releases read of one title.
const MOST: usize = 80;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub hash: String,
    pub title: String,
    pub filename: String,
    /// "4K", "1080p", "720p", "480p" or "".
    pub resolution: String,
    pub hdr: String,
    pub size_text: String,
    pub size_bytes: u64,
    pub seeders: u32,
    pub source: String,
    /// TorBox has it, so it can be watched at once.
    pub cached: bool,
}

pub struct Index {
    base: String,
    searches: Mutex<HashMap<String, (Vec<Release>, Instant)>>,
}

impl Index {
    /// `base`: another address the index is at, for tests.
    pub fn new(base: Option<String>) -> Index {
        let base = base.unwrap_or_else(|| TORRENTIO.into());
        Index {
            base: base.trim_end_matches('/').into(),
            searches: Mutex::default(),
        }
    }

    /// The releases of a film, or of an episode when `episode` gives its season and number:
    /// those that are ready at TorBox first, then the sharpest.
    pub fn releases(
        &self,
        account: &Account,
        imdb: &str,
        episode: Option<(i32, i32)>,
    ) -> Result<Vec<Release>, String> {
        let digits = imdb.trim().strip_prefix("tt").unwrap_or("");
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Invalid IMDb ID".into());
        }
        let what = match episode {
            Some((season, episode)) => {
                format!("series/tt{digits}:{}:{}", season.max(1), episode.max(1))
            }
            None => format!("movie/tt{digits}"),
        };
        let searches = || self.searches.lock().unwrap_or_else(|p| p.into_inner());
        searches().retain(|_, (_, at)| at.elapsed() < REMEMBERED);
        if let Some((found, _)) = searches().get(&what) {
            return Ok(found.clone());
        }
        let page = format!("{}/stream/{what}.json", self.base);
        let mut found = read(&web::ask(&page).json()?);
        if found.is_empty() {
            return Ok(found);
        }
        let hashes: Vec<String> = found.iter().map(|r| r.hash.clone()).collect();
        let ready = account.ready_at_torbox(&hashes).unwrap_or_default();
        for r in &mut found {
            r.cached = ready.contains(&r.hash);
        }
        found.sort_by_key(|r| Reverse((r.cached, sharpness(&r.resolution), r.seeders)));
        searches().insert(what, (found.clone(), Instant::now()));
        Ok(found)
    }
}

/// 4 for 4K, 3 for 1080p, 2 for 720p, 1 for less, 0 when nobody says.
pub fn sharpness(resolution: &str) -> u8 {
    match resolution {
        "4K" => 4,
        "1080p" => 3,
        "720p" => 2,
        "" => 0,
        _ => 1,
    }
}

/// The films in the index's answer, each once. Programs, archives and copies filmed in a
/// cinema are left out.
fn read(answer: &Value) -> Vec<Release> {
    let mut seen = HashSet::new();
    let streams = answer.get("streams").map(Value::arr).unwrap_or_default();
    let real = streams.iter().filter_map(release);
    real.filter(|r| seen.insert(r.hash.clone()))
        .take(MOST)
        .collect()
}

fn release(stream: &Value) -> Option<Release> {
    let hash = stream.s("infoHash").trim().to_ascii_lowercase();
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hints = stream.get("behaviorHints");
    let filename = hints.map_or("", |h| h.s("filename").trim());
    if !filename.is_empty() && !VIDEO_EXT.contains(&ext(filename).as_str()) {
        return None;
    }
    // The name is on the first line, seeders, size and source on the others.
    let about = stream.s("title");
    let title = about.lines().next().unwrap_or("").trim();
    if title.is_empty() || filmed_in_a_cinema(title) {
        return None;
    }
    let after = |sign: char| {
        let line = about.lines().skip(1).find(|l| l.contains(sign))?;
        let text = line.split_once(sign)?.1;
        Some(text.trim_start_matches('\u{FE0F}').trim())
    };
    let seeders = after('👤').and_then(|t| t.split_whitespace().next());
    let mut size = after('💾').unwrap_or("").split_whitespace();
    let size = size.next().zip(size.next());
    let (resolution, hdr) = quality(&format!("{} {title}", stream.s("name")));
    Some(Release {
        hash,
        title: title.into(),
        filename: filename.into(),
        resolution: resolution.into(),
        hdr,
        size_text: size.map_or(String::new(), |(n, unit)| format!("{n} {unit}")),
        size_bytes: size.map_or(0, |(n, unit)| bytes(n, unit)),
        seeders: seeders.and_then(|n| n.parse().ok()).unwrap_or(0),
        source: after('⚙').unwrap_or("").into(),
        cached: false,
    })
}

fn filmed_in_a_cinema(title: &str) -> bool {
    const TAGS: [&str; 8] = [
        "CAM", "HDCAM", "CAMRIP", "TS", "HDTS", "TELESYNC", "TC", "TELECINE",
    ];
    let words = title.split(|c: char| !c.is_ascii_alphanumeric());
    words
        .into_iter()
        .any(|w| TAGS.iter().any(|t| w.eq_ignore_ascii_case(t)))
}

fn quality(name: &str) -> (&'static str, String) {
    let name = name.to_ascii_lowercase();
    let says = |any: &[&str]| any.iter().any(|k| name.contains(k));
    let resolution = match () {
        _ if says(&["2160p", "4k", "uhd"]) => "4K",
        _ if says(&["1080p"]) => "1080p",
        _ if says(&["720p"]) => "720p",
        _ if says(&["480p"]) => "480p",
        _ => "",
    };
    let mut hdr = vec![];
    if says(&["dv", "dovi", "dolby vision"]) {
        hdr.push("DV");
    }
    if says(&["hdr10+"]) {
        hdr.push("HDR10+");
    } else if says(&["hdr"]) {
        hdr.push("HDR");
    }
    (resolution, hdr.join(" · "))
}

/// A GB as the index and the page count it.
pub const GB: u64 = 1 << 30;

fn bytes(number: &str, unit: &str) -> u64 {
    let shift = match unit.to_ascii_uppercase().as_str() {
        "TB" | "TIB" => 40,
        "GB" | "GIB" => 30,
        "MB" | "MIB" => 20,
        "KB" | "KIB" => 10,
        _ => 0,
    };
    let number: f64 = number.parse().unwrap_or(0.0);
    (number * (1u64 << shift) as f64) as u64
}

impl Release {
    /// A file somebody has already, as far as its name and size tell.
    pub fn owned(hash: &str, filename: &str, size_bytes: u64) -> Release {
        let (resolution, hdr) = quality(filename);
        Release {
            hash: hash.trim().to_ascii_lowercase(),
            title: filename.into(),
            filename: filename.into(),
            resolution: resolution.into(),
            hdr,
            size_text: String::new(),
            size_bytes,
            seeders: 0,
            source: String::new(),
            cached: true,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("hash", self.hash.as_str());
        o.push("title", self.title.as_str());
        o.push("filename", self.filename.as_str());
        o.push("resolution", self.resolution.as_str());
        o.push("hdr", self.hdr.as_str());
        o.push("size_text", self.size_text.as_str());
        o.push("size_bytes", self.size_bytes as i64);
        o.push("seeders", self.seeders as i64);
        o.push("source", self.source.as_str());
        o.push("cached", self.cached);
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_and_cinema_copies_are_left_out() {
        let answer = r#"{"streams":[
            {"name":"Torrentio\n4k DV | HDR10+","title":"Example.2024.2160p.REMUX.DV.HDR10+\n\uD83D\uDC64 120 \uD83D\uDCBE 42.5 GB \u2699\uFE0F RARBG","infoHash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","behaviorHints":{"filename":"Example.2024.2160p.mkv"}},
            {"name":"Torrentio\n1080p","title":"Example.2024.1080p.FAKE","infoHash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","behaviorHints":{"filename":"setup.exe"}},
            {"name":"Torrentio\n1080p","title":"Example.2024.HDCAM.1080p","infoHash":"cccccccccccccccccccccccccccccccccccccccc","behaviorHints":{"filename":"Example.cam.mp4"}}
        ]}"#;
        let found = read(&shared::json::parse(answer).unwrap());
        let [r] = found.as_slice() else {
            panic!("{found:?}")
        };
        assert_eq!(r.hash, "a".repeat(40));
        assert_eq!(
            (r.resolution.as_str(), r.hdr.as_str()),
            ("4K", "DV · HDR10+")
        );
        assert_eq!((r.seeders, r.size_text.as_str()), (120, "42.5 GB"));
        assert_eq!(r.size_bytes, 45_634_027_520);
        assert_eq!(r.source, "RARBG");
    }
}
