//! Choosing which release of a film to take.
//!
//! - `index`: the releases there are.
//! - `preferences`: what the owner wants of them, always and for one title.
//! - `wishes`: what one search is for: those, and what was typed for it.
//! - `instructions`: reads wishes from a sentence somebody wrote, by the AI.
//! - `known_words`: the same without the AI, and a check on it.
//! - `looking`: looks into a release, before it is taken.
//! - `judging`: what each release is and how it meets the preferences, best first.
//! - `advising`: the one to take, and why in a line.
//! - `finding`: all of these, one after the other.

pub mod advising;
pub mod finding;
pub mod index;
pub mod instructions;
pub mod judging;
mod known_words;
pub mod looking;
mod measured;
pub mod preferences;
pub mod wishes;

use std::sync::Arc;

/// What choosing needs to remember.
pub struct Choosing {
    pub index: index::Index,
    pub preferences: Arc<preferences::Store>,
    pub looks: Arc<looking::Looks>,
    pub readings: instructions::Readings,
}

/// `s` in at most `max` characters, cut at a word where it can be, ending in "…" when cut.
pub fn cap(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    if let Some(i) = out.rfind(' ').filter(|&i| i > max / 2) {
        out.truncate(i);
    }
    let out = out.trim_end_matches([' ', ',', '.', ';', ':', '-']);
    format!("{out}…")
}

#[cfg(test)]
mod tests {
    use super::cap;

    #[test]
    fn cap_is_a_hard_limit_on_any_text() {
        let long = cap(&"word ".repeat(100), 120);
        assert!(long.chars().count() <= 120 && long.ends_with('…'));
        assert_eq!(cap(&"x".repeat(400), 120).chars().count(), 120);
        assert!(cap(&"é".repeat(300), 120).chars().count() <= 120);
        assert_eq!(cap("short", 120), "short");
    }
}
