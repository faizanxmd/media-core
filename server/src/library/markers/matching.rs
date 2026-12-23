//! The sound episodes share: the longest stretch two fingerprints have in common, what a season
//! agrees on, and where credits start by black pictures and silence. No files and no ffmpeg here.

use crate::library::{Span, TitleKind};
use std::collections::HashMap;

/// Seconds between chromaprint sub-fingerprints (1365 samples at 11025 Hz).
pub const ITEM_SECS: f64 = 1365.0 / 11025.0;
/// How much sound one sub-fingerprint hears past its start: a 4096-sample frame plus the
/// 15 frames after it its filters look across.
pub const ITEM_REACH: f64 = (4096.0 + 15.0 * 1365.0) / 11025.0;
/// A sub-fingerprint still matches when about two thirds of what it hears is shared, so a
/// shared stretch ends this far past its last match.
pub const MATCH_REACH: f64 = ITEM_REACH * 2.0 / 3.0;
/// Seconds listened to at the start of an episode for its intro.
pub const HEAD_SECS: f64 = 600.0;
/// Seconds listened to at the end of an episode for its credits.
pub const TAIL_SECS: f64 = 360.0;
pub const INTRO_MIN: f64 = 15.0;
pub const INTRO_MAX: f64 = 240.0;
pub const CREDITS_MIN: f64 = 15.0;
/// Two sub-fingerprints are the same sound when at most this many of their bits differ.
const MAX_BITS: u32 = 6;
/// A shared stretch may have holes this long (a sound effect over the theme).
const MAX_GAP_SECS: f64 = 3.5;
/// Of a shared stretch, at least this share of sub-fingerprints must match.
const MIN_DENSITY: f64 = 0.6;
/// Each episode is compared with this many episodes on either side of it.
pub(super) const NEIGHBOURS: usize = 3;

/// The same stretch of sound, in each of the two fingerprints' seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shared {
    pub a: Span,
    pub b: Span,
}

fn same(x: u32, y: u32) -> bool {
    (x ^ y).count_ones() <= MAX_BITS
}

/// Shifts (index in `a` minus index in `b`) worth lining up: those where identical
/// sub-fingerprints agree, or, failing that, those where most nearly-identical ones do.
fn candidate_shifts(a: &[u32], b: &[u32], min_items: usize) -> Vec<isize> {
    let mut index: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, &v) in a.iter().enumerate() {
        let e = index.entry(v).or_default();
        // Silence and steady tones repeat one value: don't let them vote everywhere.
        if e.len() < 4 {
            e.push(i);
        }
    }
    let mut votes: HashMap<isize, usize> = HashMap::new();
    for (j, v) in b.iter().enumerate() {
        for &i in index.get(v).into_iter().flatten() {
            *votes.entry(i as isize - j as isize).or_default() += 1;
        }
    }
    let mut top: Vec<(isize, usize)> = votes.into_iter().filter(|&(_, n)| n >= 3).collect();
    if top.is_empty() {
        // Re-encoded sound rarely repeats a value exactly: count near matches at every shift.
        let need = (min_items / 2).max(1);
        top = (-(b.len() as isize) + 1..a.len() as isize)
            .map(|s| {
                let lo = s.max(0) as usize;
                let hi = a.len().min((b.len() as isize + s).max(0) as usize);
                let n = (lo..hi)
                    .filter(|&i| same(a[i], b[(i as isize - s) as usize]))
                    .count();
                (s, n)
            })
            .filter(|&(_, n)| n >= need)
            .collect();
    }
    top.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    top.truncate(6);
    let mut out: Vec<isize> = Vec::new();
    // A neighbouring shift sometimes lines up a little better.
    for (s, _) in top {
        for d in [0, -1, 1] {
            if !out.contains(&(s + d)) {
                out.push(s + d);
            }
        }
    }
    out
}

/// Stretches matching at `shift`, holes no longer than `max_gap`: (first, last, matched)
/// as indices into `a`.
fn runs(a: &[u32], b: &[u32], shift: isize, max_gap: usize) -> Vec<(usize, usize, usize)> {
    let lo = shift.max(0) as usize;
    let hi = a.len().min((b.len() as isize + shift).max(0) as usize);
    let mut out = Vec::new();
    let mut cur: Option<(usize, usize, usize)> = None;
    for i in lo..hi {
        if !same(a[i], b[(i as isize - shift) as usize]) {
            continue;
        }
        cur = match cur {
            Some((f, l, n)) if i - l <= max_gap + 1 => Some((f, i, n + 1)),
            Some(r) => {
                out.push(r);
                Some((i, i, 1))
            }
            None => Some((i, i, 1)),
        };
    }
    out.extend(cur);
    out
}

/// `run` without the stray matches at its ends: each end moves in until most of the second
/// after (or before) it matches.
fn tighten(
    a: &[u32],
    b: &[u32],
    shift: isize,
    (mut f, mut l): (usize, usize),
) -> (usize, usize, usize) {
    const W: usize = 8;
    let hit = |i: usize| same(a[i], b[(i as isize - shift) as usize]);
    let dense =
        |from: usize, to: usize| (from..=to).filter(|&i| hit(i)).count() * 4 >= (to - from + 1) * 3;
    while l - f >= W && !(hit(f) && dense(f, f + W - 1)) {
        f += 1;
    }
    while l - f >= W && !(hit(l) && dense(l + 1 - W, l)) {
        l -= 1;
    }
    (f, l, (f..=l).filter(|&i| hit(i)).count())
}

/// Whether a stretch of fingerprint is real sound rather than silence or one held note
/// (which match anything like them). Neighbouring sub-fingerprints hear mostly the same
/// frames, so sound is judged by how it changes over about a second.
fn lively(fp: &[u32]) -> bool {
    const STEP: usize = 8;
    if fp.len() <= STEP {
        return false;
    }
    let changes = fp
        .windows(STEP + 1)
        .filter(|w| !same(w[0], w[STEP]))
        .count();
    let mut distinct: Vec<u32> = fp.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    // A looping riff repeats its values; silence and held notes have only a handful.
    changes * 2 >= fp.len() - STEP && distinct.len() >= 24
}

/// The longest stretch of sound `a` and `b` share, `min_secs` to `max_secs` long.
pub fn shared_span(a: &[u32], b: &[u32], min_secs: f64, max_secs: f64) -> Option<Shared> {
    let min_items = (min_secs / ITEM_SECS).ceil() as usize;
    if a.len() < min_items || b.len() < min_items {
        return None;
    }
    let max_gap = (MAX_GAP_SECS / ITEM_SECS).round() as usize;
    let mut best: Option<(usize, isize, usize, usize)> = None;
    for shift in candidate_shifts(a, b, min_items) {
        for (f, l, _) in runs(a, b, shift, max_gap) {
            let (f, l, n) = tighten(a, b, shift, (f, l));
            let len = l - f + 1;
            let secs = (l - f) as f64 * ITEM_SECS + MATCH_REACH;
            if secs < min_secs
                || secs > max_secs
                || (n as f64) < len as f64 * MIN_DENSITY
                || !lively(&a[f..=l])
            {
                continue;
            }
            if best.is_none_or(|(bn, ..)| n > bn) {
                best = Some((n, shift, f, l));
            }
        }
    }
    let (_, shift, f, l) = best?;
    let span = |first: usize, last: usize| {
        (
            first as f64 * ITEM_SECS,
            last as f64 * ITEM_SECS + MATCH_REACH,
        )
    };
    let (fb, lb) = ((f as isize - shift) as usize, (l as isize - shift) as usize);
    Some(Shared {
        a: span(f, l),
        b: span(fb, lb),
    })
}

/// The span most of `spans` agree on (overlapping by half the shorter at least), as the
/// median start and end of those that agree; None when fewer than `need` agree.
pub fn consensus(spans: &[Span], need: usize) -> Option<Span> {
    let agree = |x: &Span, y: &Span| {
        let overlap = x.1.min(y.1) - x.0.max(y.0);
        overlap > 0.0 && overlap >= 0.5 * (x.1 - x.0).min(y.1 - y.0)
    };
    let mut best: Option<Vec<Span>> = None;
    for s in spans {
        let group: Vec<Span> = spans.iter().copied().filter(|o| agree(s, o)).collect();
        let better = match &best {
            None => true,
            Some(b) => group.len() > b.len(),
        };
        if better {
            best = Some(group);
        }
    }
    let group = best.filter(|g| g.len() >= need.max(1))?;
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    };
    Some((
        median(group.iter().map(|s| s.0).collect()),
        median(group.iter().map(|s| s.1).collect()),
    ))
}

/// What was heard of one episode: the start, the end (from `tail_start` s), its length.
#[derive(Clone, Debug, PartialEq)]
pub struct Print {
    pub head: Vec<u32>,
    pub tail: Vec<u32>,
    pub tail_start: f64,
    pub dur: f64,
}

/// What a season's episodes share: for each, its intro and credits (seconds into it).
pub fn season_markers(prints: &[Option<&Print>]) -> Vec<(Option<Span>, Option<Span>)> {
    let n = prints.len();
    let mut intros: Vec<Vec<Span>> = vec![Vec::new(); n];
    let mut credits: Vec<Vec<Span>> = vec![Vec::new(); n];
    let mut peers = vec![0usize; n];
    for i in 0..n {
        for j in i + 1..n.min(i + 1 + NEIGHBOURS) {
            let (Some(a), Some(b)) = (prints[i], prints[j]) else {
                continue;
            };
            peers[i] += 1;
            peers[j] += 1;
            if let Some(s) = shared_span(&a.head, &b.head, INTRO_MIN, INTRO_MAX) {
                intros[i].push(s.a);
                intros[j].push(s.b);
            }
            if let Some(s) = shared_span(&a.tail, &b.tail, CREDITS_MIN, TAIL_SECS) {
                credits[i].push((s.a.0 + a.tail_start, s.a.1 + a.tail_start));
                credits[j].push((s.b.0 + b.tail_start, s.b.1 + b.tail_start));
            }
        }
    }
    (0..n)
        .map(|i| {
            // With several to compare with, one alone agreeing may be a song both play.
            let need = if peers[i] >= 3 { 2 } else { 1 };
            let intro = consensus(&intros[i], need);
            let credits = consensus(&credits[i], need).and_then(|(a, b)| {
                let dur = prints[i]?.dur;
                // Credits run out the episode; a shared stretch past its middle only.
                (a >= dur * 0.5).then_some((a, if dur - b < 15.0 { dur } else { b }))
            });
            (intro, credits)
        })
        .collect()
}

/// Where credits start, from black pictures and silence (seconds into the file) in the end
/// of it from `from`; `dur` is its length. Rolling credits are pictures mostly black from a
/// point on; failing that, the last fade to black with silence that leaves room for some.
pub fn credits_from_cues(black: &[Span], silence: &[Span], from: f64, dur: f64) -> Option<Span> {
    let black_in = |a: f64, b: f64| -> f64 {
        black
            .iter()
            .map(|s| (s.1.min(b) - s.0.max(a)).max(0.0))
            .sum()
    };
    let rolling = black.iter().find(|s| {
        s.0 >= from && s.1 - s.0 >= 10.0 && dur - s.0 >= CREDITS_MIN && {
            black_in(s.0, dur) >= 0.6 * (dur - s.0)
        }
    });
    if let Some(s) = rolling {
        return Some((s.0, dur));
    }
    black
        .iter()
        .filter(|b| b.0 >= from && b.1 - b.0 >= 0.4 && dur - b.1 >= 30.0)
        .filter(|b| {
            silence
                .iter()
                .any(|s| s.1 - s.0 >= 0.8 && s.0 < b.1 + 0.25 && s.1 > b.0 - 0.25)
        })
        .map(|b| b.1)
        .fold(None, |m: Option<f64>, t| Some(m.map_or(t, |m| m.max(t))))
        .map(|t| (t, dur))
}

/// How much of the end is watched for credits: films have longer ones.
pub fn cue_window(kind: TitleKind, dur: f64) -> f64 {
    match kind {
        TitleKind::Movie => (dur * 0.12).clamp(180.0, 900.0),
        _ => (dur * 0.2).clamp(120.0, TAIL_SECS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic stream of unrelated sub-fingerprints.
    fn noise(seed: u64, n: usize) -> Vec<u32> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 16) as u32
            })
            .collect()
    }

    fn secs(n: usize) -> f64 {
        n as f64 * ITEM_SECS
    }

    /// `pre` items of noise, then `theme`, then noise up to `len`.
    fn episode(seed: u64, pre: usize, theme: &[u32], len: usize) -> Vec<u32> {
        let mut v = noise(seed, pre);
        v.extend_from_slice(theme);
        v.extend(noise(seed + 1000, len.saturating_sub(v.len())));
        v
    }

    /// Flips `bits` low bits of every `every`th item (a re-encode's small differences).
    fn smudge(v: &mut [u32], every: usize, bits: u32) {
        for x in v.iter_mut().step_by(every) {
            *x ^= (1u32 << bits) - 1;
        }
    }

    fn close(x: f64, y: f64, tol: f64) -> bool {
        (x - y).abs() <= tol
    }

    #[test]
    fn finds_an_intro_shifted_between_two_episodes() {
        let theme = noise(7, 400); // ~50 s
        let a = episode(1, 100, &theme, 3000);
        let b = episode(2, 650, &theme, 3000);
        let s = shared_span(&a, &b, INTRO_MIN, INTRO_MAX).expect("shared");
        assert!(close(s.a.0, secs(100), 0.01), "{s:?}");
        assert!(close(s.b.0, secs(650), 0.01), "{s:?}");
        let len = secs(399) + MATCH_REACH;
        assert!(close(s.a.1 - s.a.0, len, 0.01) && close(s.b.1 - s.b.0, len, 0.01));
    }

    #[test]
    fn near_matches_and_small_holes_still_count() {
        let theme = noise(9, 300);
        let mut a = episode(3, 50, &theme, 2000);
        let mut b = episode(4, 0, &theme, 2000);
        // Every third item differs in 4 bits, and a 2 s sound effect covers part of b.
        smudge(&mut a[50..350], 3, 4);
        smudge(&mut b[..300], 2, 3);
        for (k, x) in b[120..136].iter_mut().enumerate() {
            *x = noise(99, 16)[k];
        }
        let s = shared_span(&a, &b, INTRO_MIN, INTRO_MAX).expect("shared");
        assert!(
            close(s.a.0, secs(50), 0.2) && close(s.b.0, 0.0, 0.2),
            "{s:?}"
        );
        assert!(close(s.a.1, secs(349) + MATCH_REACH, 0.2), "{s:?}");
    }

    #[test]
    fn matches_without_any_identical_values_found_by_scanning_shifts() {
        let theme = noise(11, 300);
        let a = episode(5, 80, &theme, 1500);
        let mut b = episode(6, 200, &theme, 1500);
        // Not one value repeats exactly, so only near matches line them up.
        for x in b.iter_mut() {
            *x ^= 1;
        }
        let s = shared_span(&a, &b, INTRO_MIN, INTRO_MAX).expect("shared");
        assert!(close(s.a.0, secs(80), 0.01) && close(s.b.0, secs(200), 0.01));
    }

    #[test]
    fn different_lengths_and_short_fingerprints_are_fine() {
        let theme = noise(13, 250);
        let a = episode(7, 10, &theme, 4800);
        let b = episode(8, 300, &theme, 600);
        assert!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX).is_some());
        assert!(shared_span(&a, &b[..50], INTRO_MIN, INTRO_MAX).is_none());
        assert!(shared_span(&[], &b, INTRO_MIN, INTRO_MAX).is_none());
    }

    #[test]
    fn unrelated_episodes_share_nothing() {
        for seed in 0..3 {
            let a = noise(seed, 2400);
            let b = noise(seed + 50, 2400);
            assert_eq!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX), None);
        }
    }

    #[test]
    fn too_short_or_too_long_a_match_is_no_intro() {
        // 10 s shared: a sting, not an intro.
        let sting = noise(21, 80);
        let a = episode(1, 100, &sting, 2000);
        let b = episode(2, 400, &sting, 2000);
        assert_eq!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX), None);
        // The same episode twice: everything matches, far longer than an intro.
        let same = noise(22, 4000);
        assert_eq!(shared_span(&same, &same, INTRO_MIN, INTRO_MAX), None);
    }

    #[test]
    fn silence_or_a_held_note_never_matches() {
        let mut a = noise(1, 1000);
        let mut b = noise(2, 1000);
        a.extend(std::iter::repeat_n(0xAAAA_0000, 400));
        b.splice(100..100, std::iter::repeat_n(0xAAAA_0000, 400));
        assert_eq!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX), None);
        // Two notes taking turns are no livelier.
        let alt: Vec<u32> = (0..400)
            .map(|i| if i % 2 == 0 { 0x1234_5678 } else { 0x8765_4321 })
            .collect();
        let a2 = episode(3, 10, &alt, 1500);
        let b2 = episode(4, 300, &alt, 1500);
        assert_eq!(shared_span(&a2, &b2, INTRO_MIN, INTRO_MAX), None);
    }

    #[test]
    fn consensus_takes_what_most_agree_on() {
        let spans = [(30.0, 80.0), (31.0, 81.0), (29.5, 80.5), (400.0, 430.0)];
        let (a, b) = consensus(&spans, 2).unwrap();
        assert!(close(a, 30.0, 0.6) && close(b, 80.5, 0.6), "{a} {b}");
        assert_eq!(consensus(&[(400.0, 430.0)], 2), None);
        assert_eq!(consensus(&[(400.0, 430.0)], 1), Some((400.0, 430.0)));
        assert_eq!(consensus(&[], 1), None);
    }

    fn print(head: Vec<u32>, tail: Vec<u32>, dur: f64) -> Print {
        let tail_start = dur - secs(tail.len());
        Print {
            head,
            tail,
            tail_start,
            dur,
        }
    }

    #[test]
    fn a_season_agrees_on_each_episodes_intro_and_credits() {
        let theme = noise(31, 480); // ~60 s
        let outro = noise(32, 400); // ~50 s
        let offsets = [0usize, 240, 600, 90, 1200];
        let eps: Vec<Print> = offsets
            .iter()
            .enumerate()
            .map(|(k, &off)| {
                let head = episode(100 + k as u64, off, &theme, 4800);
                // Each episode's credits start 2000 items into its 2900-item tail.
                let tail = episode(200 + k as u64, 2000, &outro, 2900);
                print(head, tail, 2400.0 + k as f64 * 30.0)
            })
            .collect();
        // One episode has no intro at all.
        let mut odd = eps.clone();
        odd[3].head = noise(999, 4800);
        let refs: Vec<Option<&Print>> = odd.iter().map(Some).collect();
        let found = season_markers(&refs);
        for (k, (intro, credits)) in found.iter().enumerate() {
            if k == 3 {
                assert_eq!(*intro, None);
            } else {
                let (a, b) = intro.expect("intro");
                assert!(close(a, secs(offsets[k]), 0.01), "ep {k}: {a}");
                assert!(close(b - a, secs(479) + MATCH_REACH, 0.01));
            }
            let (a, b) = credits.expect("credits");
            let p = &odd[k];
            assert!(close(a, p.tail_start + secs(2000), 0.01), "ep {k}: {a}");
            assert!(close(b, p.tail_start + secs(2399) + MATCH_REACH, 0.01));
        }
    }

    #[test]
    fn a_missing_print_or_a_lone_episode_gives_nothing() {
        let theme = noise(41, 300);
        let a = print(episode(1, 0, &theme, 2000), vec![], 1800.0);
        assert_eq!(season_markers(&[Some(&a)]), vec![(None, None)]);
        assert_eq!(season_markers(&[Some(&a), None]), vec![(None, None); 2]);
    }

    #[test]
    fn credits_from_rolling_black_or_a_fade_with_silence() {
        // Rolling credits: mostly black from 2500 s to the end at 2640 s.
        let black = [(1200.0, 1201.0), (2500.0, 2560.0), (2561.0, 2630.0)];
        assert_eq!(
            credits_from_cues(&black, &[], 2300.0, 2640.0),
            Some((2500.0, 2640.0))
        );
        // Fades: the last with silence that leaves 30 s wins; one without silence doesn't count.
        let black = [
            (2400.0, 2401.0),
            (2500.0, 2501.5),
            (2560.0, 2561.0),
            (2630.0, 2639.0),
        ];
        let silence = [(2399.8, 2401.5), (2500.2, 2502.0), (2629.0, 2640.0)];
        assert_eq!(
            credits_from_cues(&black, &silence, 2300.0, 2640.0),
            Some((2501.5, 2640.0))
        );
        // Before the window, or nothing at all: no credits.
        assert_eq!(
            credits_from_cues(&[(100.0, 101.0)], &[(100.0, 102.0)], 2300.0, 2640.0),
            None
        );
        assert_eq!(credits_from_cues(&[], &[], 2300.0, 2640.0), None);
    }
}
