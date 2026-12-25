//! Which release to take, and why, in a line short enough to read at a glance.

use crate::choosing::cap;
use crate::choosing::index::GB;
use crate::choosing::judging::{Judged, State};
use std::cmp::Reverse;

/// The longest reason, in characters, whoever gives it.
pub const REASON_MAX: usize = 120;

/// The place of the best release in `ranked`, if any will do, and the reason.
pub fn recommend(ranked: &[Judged]) -> (Option<usize>, String) {
    let best = ranked.iter().position(Judged::eligible);
    (best, reason_for(best.map(|i| &ranked[i]), ranked))
}

/// Why `best` is the one to take of `ranked`, or why there is none.
pub fn reason_for(best: Option<&Judged>, ranked: &[Judged]) -> String {
    let why = match best {
        Some(best) => why_this(best, ranked),
        None => why_none(ranked),
    };
    cap(&why, REASON_MAX)
}

/// Names what is required that most releases don't have.
fn why_none(ranked: &[Judged]) -> String {
    if ranked.is_empty() {
        return "No releases found.".into();
    }
    let mut missing: Vec<(&str, usize)> = Vec::new();
    let checks = ranked.iter().flat_map(|j| &j.checks);
    for c in checks.filter(|c| c.required && !c.met()) {
        match missing.iter_mut().find(|(label, _)| *label == c.label) {
            Some((_, times)) => *times += 1,
            None => missing.push((&c.label, 1)),
        }
    }
    missing.sort_by_key(|&(_, times)| Reverse(times));
    let names: Vec<&str> = missing.iter().take(3).map(|&(label, _)| label).collect();
    let names = names.join(", ");
    if ranked.iter().any(|j| !j.excluded()) {
        return format!(
            "Nothing confirmed for {names}. Check the releases or change requirements."
        );
    }
    format!("No release meets {names}.")
}

fn why_this(best: &Judged, ranked: &[Judged]) -> String {
    let what = match best.describe() {
        unknown if unknown.is_empty() => "Best match".into(),
        what => what,
    };
    let instant = if best.release.cached { ", instant" } else { "" };
    let mut reasons = vec![format!("{what}{instant}")];
    reasons.extend(about_the_preferences(best));
    reasons.extend(beside_the_others(best, ranked));
    if best.facts.starved() {
        reasons.push("Low bitrate".into());
    }
    // As many as fit.
    let mut why = reasons.remove(0);
    for reason in reasons {
        let longer = format!("{why}. {reason}");
        if longer.chars().count() >= REASON_MAX {
            break;
        }
        why = longer;
    }
    format!("{why}.")
}

fn about_the_preferences(best: &Judged) -> Option<String> {
    if let Some(c) = best.checks.iter().find(|c| !c.met()) {
        return Some(format!("{} not confirmed", c.label));
    }
    let seen = best.checks.iter().any(|c| c.state == State::Confirmed);
    let how = if seen { "confirmed" } else { "by label" };
    let labels: Vec<&str> = best.checks.iter().map(|c| c.label.as_str()).collect();
    let labels = labels.get(..2).unwrap_or(&labels).join(" and ");
    (!labels.is_empty()).then(|| format!("{labels} {how}"))
}

/// What was given up for it, or what it saves.
fn beside_the_others(best: &Judged, ranked: &[Judged]) -> Option<String> {
    let better = ranked.iter().find(|j| j.quality() > best.quality());
    if let Some(j) = better {
        let fails = j.checks.iter();
        let mut fails = fails.filter(|c| c.required && c.state == State::Unmet);
        return match fails.next() {
            Some(c) => Some(format!("Higher quality fails {}", c.label)),
            None if best.release.cached && !j.release.cached => {
                Some(format!("{} is not instant", j.describe()))
            }
            None => None,
        };
    }
    let size = best.release.size_bytes;
    let larger = |j: &&Judged| j.quality() == best.quality() && j.release.size_bytes > size;
    let similar = ranked.iter().find(larger).filter(|_| size > 0)?;
    let saved = (similar.release.size_bytes - size) as f64 / GB as f64;
    let digits = if saved >= 10.0 { 0 } else { 1 };
    let saved = format!("{saved:.digits$} GB smaller than a similar copy");
    Some(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choosing::index::Release;
    use crate::choosing::judging::{judge, rank, Title};
    use crate::choosing::looking::{Look, Spot};
    use crate::choosing::preferences::Prefs;
    use shared::json::{self, Value};

    fn release(hash: char, name: &str, gb: f64, cached: bool) -> (Release, Option<Look>) {
        let resolution = ["2160p", "1080p"].into_iter().find(|r| name.contains(r));
        let release = Release {
            hash: hash.to_string().repeat(40),
            title: name.into(),
            filename: format!("{name}.mkv"),
            resolution: resolution.unwrap_or("").replace("2160p", "4K"),
            hdr: String::new(),
            size_text: format!("{gb} GB"),
            size_bytes: (gb * GB as f64) as u64,
            seeders: 10,
            source: String::new(),
            cached,
        };
        (release, None)
    }

    fn looked_into(name: &str, media: &str, spot: Option<f64>) -> (Release, Option<Look>) {
        let look = Look {
            media: Some(json::parse(media).unwrap()),
            spot: spot.map(|ratio| Spot { ratio, at: 3000 }),
        };
        (release('a', name, 20.0, true).0, Some(look))
    }

    /// Ranks them for an English film of two and a half hours.
    fn ranked(releases: Vec<(Release, Option<Look>)>, prefs: &str) -> Vec<Judged> {
        let prefs = json::parse(prefs)
            .and_then(|v| Prefs::from_json(&v))
            .unwrap();
        let title = Title {
            language: "English".into(),
            runtime: 150,
        };
        let releases = releases.into_iter();
        let mut all: Vec<Judged> = releases.map(|(r, l)| judge(r, l, &prefs, &title)).collect();
        rank(&mut all);
        all
    }

    fn order(ranked: &[Judged]) -> String {
        ranked.iter().map(|j| &j.release.hash[..1]).collect()
    }

    #[test]
    fn quality_first_then_the_smaller_file() {
        let all = ranked(
            vec![
                release('a', "Film.2014.1080p.WEB-DL.DDP5.1", 8.0, true),
                release('b', "Film.2014.2160p.WEB-DL.DV.HDR10", 25.0, true),
                release('c', "Film.2014.2160p.WEB-DL.DV.HDR10.x", 40.0, true),
                release(
                    'd',
                    "Film.2014.2160p.REMUX.DV.HDR10.TrueHD.Atmos",
                    80.0,
                    true,
                ),
            ],
            "{}",
        );
        assert_eq!(order(&all), "dbca");
        let (best, why) = recommend(&all);
        assert_eq!(best, Some(0));
        assert_eq!(why, "4K Dolby Vision remux, instant.");
        let (_, why) = recommend(&all[1..]);
        assert_eq!(
            why,
            "4K Dolby Vision WEB-DL, instant. 15 GB smaller than a similar copy."
        );
    }

    #[test]
    fn instant_beats_uncached_and_starved_ranks_lower() {
        let all = ranked(
            vec![
                // Under 3 Mb/s: too little for 4K.
                release('a', "Film.2160p.WEB-DL", 3.0, true),
                release('b', "Film.2160p.WEB-DL.HDR", 20.0, false),
                release('c', "Film.2160p.WEB-DL", 18.0, true),
            ],
            "{}",
        );
        assert_eq!(order(&all), "cab");
        assert_eq!(
            recommend(&all).1,
            "4K WEB-DL, instant. 4K HDR WEB-DL is not instant."
        );
    }

    #[test]
    fn what_is_required_must_be_seen() {
        let wanted =
            r#"{"language":{"value":"english","required":true},"framing":{"value":"imax"}}"#;
        let russian = "Film.2160p.IMAX.WEB-DL.RUS";
        let all = ranked(
            vec![
                release('a', russian, 20.0, true),
                release('b', "Film.2160p.WEB-DL.ENG", 20.0, true),
            ],
            wanted,
        );
        // The first may still have English: that waits for a look, it isn't dropped.
        assert_eq!(order(&all), "ba");
        assert!(all[0].eligible() && all[1].pending() && !all[1].excluded());
        let only_russian = r#"{"tracks":["DD+ 5.1 · Russian"]}"#;
        let all = ranked(vec![looked_into(russian, only_russian, None)], wanted);
        assert!(all[0].excluded());
        let (best, why) = recommend(&all);
        assert_eq!(best, None);
        assert_eq!(why, "No release meets English audio.");
    }

    #[test]
    fn imax_claims_are_checked_against_the_frame_not_proven() {
        let wanted = r#"{"framing":{"value":"imax","required":true}}"#;
        let judged = |frame: &str, spot| {
            let film = looked_into("Film.IMAX.2160p", frame, spot);
            ranked(vec![film], wanted).remove(0)
        };
        assert!(judged(r#"{"w":3840,"h":1600}"#, None).excluded());
        let tall = judged(r#"{"w":3840,"h":2160}"#, Some(1.78));
        assert_eq!(tall.checks[0].state, State::Labelled);
        assert_eq!(tall.checks[0].note, "Labelled IMAX, one frame 1.78:1");
    }

    #[test]
    fn nothing_found_is_said_plainly() {
        assert_eq!(recommend(&[]), (None, "No releases found.".into()));
        let wanted = r#"{"size":{"value":"max","required":true,"param":"5"}}"#;
        let all = ranked(vec![release('a', "Film.2160p.WEB-DL", 20.0, true)], wanted);
        let said = (None, "No release meets Under 5 GB.".to_string());
        assert_eq!(recommend(&all), said);
        assert_ne!(all[0].to_json(), Value::Null);
    }
}
