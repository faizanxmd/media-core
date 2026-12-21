//! Release preferences, evidence-based ranking, and AI curation.

#[cfg(test)]
use crate::json::JsonExt;
mod ai;
mod eval;
mod prefs;

pub use ai::*;
pub use eval::*;
pub use prefs::*;

use crate::json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

/// The longest reason a recommendation carries, in characters, wherever it came from.
pub const REASON_MAX: usize = 120;
/// The longest written instruction kept.
pub const NOTE_MAX: usize = 240;
/// Releases probed for one choice.
pub const PROBE_MAX: usize = 3;

/// Criteria in the order they are shown, with their allowed values.
pub const CRITERIA: &[(&str, &[&str])] = &[
    ("framing", &["original", "imax", "open_matte", "ratio"]),
    ("picture", &["4k", "1080p", "disc"]),
    ("hdr", &["hdr", "dv", "hdr10", "sdr"]),
    ("language", &["english", "original", "other"]),
    ("audio", &["lossless", "atmos"]),
    ("size", &["max"]),
];

/// `s` cut to at most `max` characters, at a word where it can, ending in "…" when cut.
pub fn cap(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    if let Some(i) = out.rfind(' ').filter(|&i| i > max / 2) {
        out.truncate(i);
    }
    let out = out
        .trim_end_matches([' ', ',', '.', ';', ':', '-'])
        .to_string();
    out + "…"
}

type Probed = (Option<Value>, Option<Spot>, std::time::Instant);

/// Probed files by info-hash, so changing preferences doesn't read the same files again.
#[derive(Default)]
pub struct Probes {
    map: Mutex<HashMap<String, Probed>>,
}

const PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

impl Probes {
    pub fn get(&self, hash: &str) -> Option<(Option<Value>, Option<Spot>)> {
        let m = self.map.lock().unwrap_or_else(|p| p.into_inner());
        m.get(hash)
            .filter(|(_, _, t)| t.elapsed() < PROBE_TTL)
            .map(|(v, s, _)| (v.clone(), *s))
    }
    pub fn put(&self, hash: &str, media: Option<Value>, spot: Option<Spot>) {
        let mut m = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() > 500 {
            m.retain(|_, (_, _, t)| t.elapsed() < PROBE_TTL);
        }
        m.insert(hash.to_string(), (media, spot, std::time::Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;
    use crate::torbox::Release;

    fn rel(hash: char, name: &str, gb: f64, cached: bool) -> Release {
        let w = format!(" {} ", name.to_ascii_lowercase().replace('.', " "));
        Release {
            hash: hash.to_string().repeat(40),
            title: name.into(),
            filename: format!("{name}.mkv"),
            resolution: if w.contains(" 2160p ") {
                "4K"
            } else if w.contains(" 1080p ") {
                "1080p"
            } else {
                ""
            }
            .into(),
            hdr: String::new(),
            size_text: format!("{gb} GB"),
            size_bytes: (gb * 1e9) as u64,
            seeders: 10,
            source: String::new(),
            cached,
        }
    }

    fn cand(r: Release) -> Candidate {
        Candidate {
            release: r,
            media: None,
            spot: None,
        }
    }

    fn prefs(json: &str) -> Prefs {
        Prefs::from_json(&json::parse(json).unwrap()).unwrap()
    }

    fn run(list: Vec<Candidate>, p: &Prefs) -> Vec<Eval> {
        let facts = TitleFacts {
            language: "English".into(),
            runtime: 150,
        };
        let mut e: Vec<Eval> = list.into_iter().map(|c| evaluate(c, p, &facts)).collect();
        rank(&mut e);
        e
    }

    #[test]
    fn ranking_filters_and_caps_work_end_to_end() {
        assert!(cap(&"word ".repeat(100), REASON_MAX).chars().count() <= REASON_MAX);
        let e = run(
            vec![
                cand(rel('a', "Film.2014.1080p.WEB-DL.DDP5.1", 8.0, true)),
                cand(rel('b', "Film.2014.2160p.WEB-DL.DV.HDR10", 25.0, true)),
                cand(rel('c', "Film.2014.2160p.WEB-DL.DV.HDR10.x", 40.0, true)),
                cand(rel(
                    'd',
                    "Film.2014.2160p.REMUX.DV.HDR10.TrueHD.Atmos",
                    80.0,
                    true,
                )),
                cand(rel('e', "Film.2014.2160p.WEB-DL", 20.0, false)),
            ],
            &Prefs::default(),
        );
        assert_eq!(e[0].candidate.release.hash, "d".repeat(40));
        assert_eq!(e[1].candidate.release.hash, "b".repeat(40));
        assert_eq!(recommend(&e).0, Some(0));

        let p = prefs(r#"{"language":{"value":"english","required":true}}"#);
        let mut media = Value::obj();
        media.push(
            "tracks",
            Value::Array(vec![Value::from("DD+ 5.1 · Russian")]),
        );
        let e = run(
            vec![Candidate {
                media: Some(media),
                ..cand(rel('a', "Film.2160p.RUS", 20.0, true))
            }],
            &p,
        );
        assert!(e[0].excluded());
        assert_eq!(recommend(&e).0, None);
    }

    #[test]
    fn interpret_and_store_round_trip() {
        let i = interpret_basic("Prefer IMAX and require English audio, under 30 GB; extra");
        assert_eq!(i.prefs.rules["framing"].value, "imax");
        assert!(i.prefs.rules["language"].required);
        assert_eq!(i.prefs.rules["size"].param, "30");
        assert_eq!(i.unsupported, vec!["extra".to_string()]);

        let down = |_: &str, _: &str| Err("timeout".to_string());
        assert_eq!(interpret("Prefer IMAX", Some(&down)).source, "basic");

        let dir = std::env::temp_dir().join(format!("mc-prefs-{}", std::process::id()));
        let path = dir.join("release-prefs.json");
        let s = Store::open(Some(path.clone()));
        s.set_defaults(prefs(r#"{"picture":{"value":"4k"},"storage":"server"}"#))
            .unwrap();
        assert!(s.set_title("../x", None).is_err());
        s.set_ai(false).unwrap();
        let s = Store::open(Some(path));
        assert_eq!(s.defaults().storage, "server");
        assert!(!s.ai_allowed());
        let _ = std::fs::remove_dir_all(dir);
    }
}
