//! Reads a request by the words this server knows, for when the AI can't. It also checks the
//! AI: a plain "no 4K" or "at least 40 GB" can't be turned around.
//!
//! It never guesses. What it doesn't know, or could mean two things, is told.

use crate::choosing::instructions::Reading;
use crate::choosing::wishes::{sensible, Order, Term, Wish};
use crate::library::names::language_name;

/// Words that mean the same as fewer or other words. The longer ones come first. Those kept
/// together with a "_" neither want nor refuse what they are about.
const SAME: &[(&str, &str)] = &[
    ("anything but", "not"),
    ("everything but", "not"),
    ("rather than", "not"),
    ("instead of", "not"),
    ("no need", "no_need"),
    ("don't need", "don't_need"),
    ("don't mind", "don't_mind"),
    ("don't care", "don't_care"),
    ("not only", "not_only"),
    ("not just", "not_just"),
    ("not necessarily", "not_necessarily"),
    ("only if", "if"),
    ("has to", "must"),
    ("have to", "must"),
    ("at most", "max"),
    ("up to", "max"),
    ("or less", "max"),
    ("or under", "max"),
    ("or smaller", "max"),
    ("less than", "max"),
    ("smaller than", "max"),
    ("lower than", "max"),
    ("at least", "min"),
    ("or more", "min"),
    ("or over", "min"),
    ("and up", "min"),
    ("more than", "min"),
    ("bigger than", "min"),
    ("larger than", "min"),
    ("greater than", "min"),
    ("higher than", "min"),
];
const REFUSALS: &[&str] = &[
    "no",
    "not",
    "nor",
    "avoid",
    "without",
    "skip",
    "never",
    "none",
    "nothing",
    "except",
    "excluding",
    "don't",
    "dont",
    "can't",
    "cant",
    "cannot",
    "doesn't",
    "isn't",
    "hate",
];
/// Where these stand differs from language to language, so what they refuse is left open.
const FOREIGN_REFUSALS: &[&str] = &[
    "kein", "keine", "keinen", "nicht", "ohne", "sin", "ningun", "ningún", "sans", "pas", "senza",
    "non", "sem", "não", "nahi", "nahin", "bina", "mat",
];
const DEMANDS: &[&str] = &[
    "require", "required", "requires", "must", "only", "need", "needs",
];
const SOFT: &[&str] = &[
    "prefer",
    "preferred",
    "preferably",
    "prefers",
    "ideally",
    "if",
    "nice",
    "maybe",
    "perhaps",
    "hopefully",
    "optional",
    "optionally",
];
const AT_MOST: &[&str] = &["max", "maximum", "under", "below", "within", "tops"];
const AT_LEAST: &[&str] = &["min", "minimum", "over", "above", "exceeding"];
const ROUGHLY: &[&str] = &["around", "about", "roughly", "approximately", "circa"];
const SUBTITLES: &[&str] = &["subtitles", "subtitle", "subs", "sub", "subbed", "captions"];
/// Words that ask for nothing by themselves.
const FILLER: &[&str] = &[
    "a",
    "an",
    "the",
    "with",
    "in",
    "and",
    "of",
    "for",
    "it",
    "is",
    "are",
    "be",
    "to",
    "i",
    "i'd",
    "i'm",
    "my",
    "me",
    "we",
    "you",
    "have",
    "has",
    "having",
    "had",
    "want",
    "wants",
    "would",
    "should",
    "could",
    "can",
    "like",
    "please",
    "version",
    "versions",
    "release",
    "releases",
    "copy",
    "file",
    "files",
    "size",
    "bitrate",
    "audio",
    "sound",
    "soundtrack",
    "track",
    "tracks",
    "picture",
    "quality",
    "video",
    "movie",
    "film",
    "one",
    "ones",
    "that",
    "this",
    "which",
    "get",
    "find",
    "give",
    "show",
    "dub",
    "dubs",
    "dubbed",
    "ratio",
    "aspect",
    "format",
    "anything",
    "something",
    "any",
    "some",
    "there",
    "there's",
    "it's",
    "possible",
    "available",
    "just",
    "still",
    "resolution",
    "source",
    "language",
    "spoken",
    "cut",
    "edition",
    "than",
    "on",
    "at",
    "as",
    "gimme",
    "thats",
    "that's",
    "its",
    "good",
    "so",
    "do",
    "then",
    "them",
    "also",
    "really",
    "limit",
];

/// What names what. The longer names come first.
fn phrases() -> Vec<(&'static str, Term)> {
    vec![
        ("original framing", Term::OriginalFraming),
        ("original aspect", Term::OriginalFraming),
        ("theatrical framing", Term::OriginalFraming),
        ("original language", Term::SpokenOriginal),
        ("original audio", Term::SpokenOriginal),
        ("open matte", Term::OpenMatte),
        ("imax", Term::Imax),
        ("director's cut", Term::DirectorsCut),
        ("directors cut", Term::DirectorsCut),
        ("extended", Term::Extended),
        ("theatrical", Term::Theatrical),
        ("ultra hd", Term::Resolution("4K")),
        ("4k", Term::Resolution("4K")),
        ("2160p", Term::Resolution("4K")),
        ("uhd", Term::Resolution("4K")),
        ("full hd", Term::Resolution("1080p")),
        ("1080p", Term::Resolution("1080p")),
        ("720p", Term::Resolution("720p")),
        ("blu ray quality", Term::Remux),
        ("disc quality", Term::Remux),
        ("remuxes", Term::Remux),
        ("remux", Term::Remux),
        ("blu ray", Term::BluRay),
        ("bluray", Term::BluRay),
        ("web dl", Term::WebDl),
        ("webdl", Term::WebDl),
        ("web", Term::WebDl),
        ("dolby vision", Term::DolbyVision),
        ("dovi", Term::DolbyVision),
        ("dv", Term::DolbyVision),
        ("hdr10+", Term::Hdr10),
        ("hdr10", Term::Hdr10),
        ("hdr", Term::Hdr),
        ("sdr", Term::Sdr),
        ("lossless", Term::Lossless),
        ("truehd", Term::Lossless),
        ("dts hd", Term::Lossless),
        ("flac", Term::Lossless),
        ("dolby atmos", Term::Atmos),
        ("atmos", Term::Atmos),
    ]
}

/// How a part of the sentence goes on from the one before.
#[derive(Clone, Copy, PartialEq)]
enum After {
    Comma,
    And,
    /// A new sentence, or "but": nothing carries over.
    Stop,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Plain,
    Soft,
    Demanded,
}

#[derive(Clone, Copy, PartialEq)]
enum Bound {
    AtMost,
    AtLeast,
}

struct Clause {
    after: After,
    words: Vec<String>,
}

impl Clause {
    fn has(&self, any: &[&str]) -> bool {
        self.words.iter().any(|w| any.contains(&w.as_str()))
    }

    /// It only names things, and so may belong to the part before it.
    fn bare(&self) -> bool {
        !self.unsure()
            && ![REFUSALS, DEMANDS, SOFT]
                .iter()
                .any(|words| self.has(words))
    }

    /// It may refuse what it names, or not want it all that much.
    fn unsure(&self) -> bool {
        self.words.iter().any(|w| w.contains('_')) || self.has(FOREIGN_REFUSALS)
    }

    fn goes_on(&self) -> bool {
        self.words.first().is_some_and(|w| w == "or" || w == "nor")
    }

    fn text(&self) -> String {
        self.words.join(" ").replace('_', " ")
    }
}

pub fn read(text: &str) -> Reading {
    let clauses = clauses(text);
    let doubtful = doubtful(&clauses);
    let mut reading = Reading::default();
    let phrases = phrases();
    let mut soft_before = false;
    for (i, clause) in clauses.iter().enumerate() {
        let one = (!doubtful[i] && !clause.unsure()).then(|| {
            let goes_on = clause.after != After::Stop && clause.bare();
            One {
                phrases: &phrases,
                clause,
                carried: soft_before && goes_on,
                out: Reading::default(),
                soft_ahead: false,
                in_doubt: false,
            }
            .read()
        });
        let Some((said, soft_ahead)) = one else {
            reading.unsupported.push(clause.text());
            soft_before = false;
            continue;
        };
        soft_before = soft_ahead;
        let mut wishes = said.wishes.into_iter();
        // "4K, or 1080p"
        let last = reading.wishes.last_mut().filter(|w| !w.refused);
        if let Some(last) = last.filter(|_| clause.goes_on()) {
            if let Some(next) = wishes.next() {
                last.terms.extend(next.terms);
            }
        }
        reading.wishes.extend(wishes);
        reading.order = reading.order.or(said.order);
        reading.unsupported.extend(said.unsupported);
    }
    reading.tidy();
    reading
}

/// Which parts may still belong to a refusal before them: "no remux, 4K or 1080p" and "no
/// Hindi and Tamil" can mean two things. A size or bitrate speaks for itself.
fn doubtful(clauses: &[Clause]) -> Vec<bool> {
    let open = |c: &Clause| {
        let limit = c.words.iter().any(|w| per_unit(w).is_some());
        c.after != After::Stop && c.bare() && !limit
    };
    let mut doubtful = vec![false; clauses.len()];
    for (i, c) in clauses.iter().enumerate() {
        let nor = c.words.first().is_some_and(|w| w == "nor");
        let ends_a_list = open(c) && (c.after == After::And || c.has(&["or"]));
        if !nor && !ends_a_list {
            continue;
        }
        let before = (0..i).rev().find(|&j| !open(&clauses[j]));
        if let Some(j) = before.filter(|&j| clauses[j].has(REFUSALS)) {
            doubtful[j + 1..i].fill(true);
            doubtful[i] |= !nor;
        }
    }
    doubtful
}

fn clauses(text: &str) -> Vec<Clause> {
    let mut plain = String::from(" ");
    let mut letters = text.chars().peekable();
    let mut before = ' ';
    while let Some(c) = letters.next() {
        let next = letters.peek().copied().unwrap_or(' ');
        let (left, right) = (before.is_ascii_digit(), next.is_ascii_digit());
        match c.to_ascii_lowercase() {
            '’' => plain.push('\''),
            ',' if left && right => plain.push('.'),
            '.' if left && right => plain.push('.'),
            '.' | ';' | '\n' | '!' | '?' => plain.push_str(" ; "),
            ',' => plain.push_str(" , "),
            '-' | '–' if left && right => plain.push_str(" to "),
            '&' => plain.push_str(" and "),
            '(' | ')' | '"' | '-' | '–' | '“' | '”' => plain.push(' '),
            '/' if matches!(before.to_ascii_lowercase(), 'b' | 't')
                && next.eq_ignore_ascii_case(&'s') =>
            {
                plain.push('p');
            }
            '/' => plain.push_str(" or "),
            c => plain.push(c),
        }
        before = c;
    }
    let mut words: Vec<String> = Vec::new();
    for word in plain.split_whitespace() {
        // "30gb"
        let digits = word.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        match per_unit(&word[digits.len()..]) {
            Some(_) if digits.parse::<f64>().is_ok() => {
                words.push(digits.into());
                words.push(word[digits.len()..].into());
            }
            _ => words.push(word.into()),
        }
    }
    let mut plain = format!(" {} ", ranges(words).join(" "));
    for (said, same) in SAME {
        plain = plain.replace(&format!(" {said} "), &format!(" {same} "));
    }

    let mut all = Vec::new();
    let mut clause = Clause {
        after: After::Stop,
        words: vec![],
    };
    for word in plain.split_whitespace() {
        let after = match word {
            "," => After::Comma,
            "and" | "plus" => After::And,
            ";" | "but" => After::Stop,
            _ => {
                clause.words.push(word.into());
                continue;
            }
        };
        let words = std::mem::take(&mut clause.words);
        if words.is_empty() {
            // ", and": the comma said it already. ". But" starts anew.
            if after == After::Stop {
                clause.after = after;
            } else if clause.after == After::Comma {
                clause.after = After::And;
            }
            continue;
        }
        let was = std::mem::replace(&mut clause.after, after);
        all.push(Clause { after: was, words });
    }
    if !clause.words.is_empty() {
        all.push(clause);
    }
    all
}

/// "between 10 and 20 GB" as "min 10 gb ; max 20 gb".
fn ranges(words: Vec<String>) -> Vec<String> {
    let number = |i: usize| words.get(i).filter(|w| w.parse::<f64>().is_ok());
    let unit = |i: usize| words.get(i).filter(|w| per_unit(w).is_some());
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let between = matches!(words[i].as_str(), "between" | "from");
        let mut at = i + usize::from(between);
        if let Some(low) = number(at) {
            at += 1;
            let low_unit = unit(at);
            at += usize::from(low_unit.is_some());
            let to = words.get(at).map(String::as_str);
            if to == Some("to") || (between && to == Some("and")) {
                if let Some((high, high_unit)) = number(at + 1).zip(unit(at + 2)) {
                    let low_unit = low_unit.unwrap_or(high_unit);
                    let bounds = ["min", low, low_unit, ";", "max", high, high_unit, ";"];
                    out.extend(bounds.map(String::from));
                    i = at + 3;
                    continue;
                }
            }
        }
        out.push(words[i].clone());
        i += 1;
    }
    out
}

/// How many GB or Mb/s one of a unit is, and whether it is a bitrate.
fn per_unit(unit: &str) -> Option<(f64, bool)> {
    Some(match unit {
        "gb" | "gib" | "gig" | "gigs" | "gigabytes" => (1.0, false),
        "mb" | "mib" | "megabytes" => (1.0 / 1024.0, false),
        "tb" | "tib" => (1024.0, false),
        "mbps" | "mbit" | "mbits" | "mbitps" | "megabits" => (1.0, true),
        "kbps" => (0.001, true),
        _ => return None,
    })
}

/// One part of the sentence being read.
struct One<'a> {
    phrases: &'a [(&'static str, Term)],
    clause: &'a Clause,
    /// The part before said "prefer", and this one goes on with the list.
    carried: bool,
    out: Reading,
    /// It says "prefer" before what it is about.
    soft_ahead: bool,
    /// A word nobody knows stands before what it names, and could refuse it.
    in_doubt: bool,
}

impl One<'_> {
    /// What it says, and whether a "prefer" in it goes on into the next part.
    fn read(mut self) -> (Reading, bool) {
        let words: Vec<&str> = self.clause.words.iter().map(String::as_str).collect();
        let subtitles = self.clause.has(SUBTITLES);
        let mut mode = if self.carried {
            Mode::Soft
        } else {
            Mode::Plain
        };
        let mut own_mode = Mode::Plain;
        let mut refusing = false;
        let (mut or, mut bound, mut roughly) = (false, None, false);
        // What was wanted in this part without a word on how much.
        let mut plain: Vec<usize> = Vec::new();
        let mut soft_word_waits = false;
        let mut unknown: Vec<&str> = Vec::new();
        let says_something = |w: &&str| w.len() > 2 || w.contains(char::is_numeric);
        let mut i = 0;
        while i < words.len() {
            let word = words[i];
            if let Some((ratio, "1")) = word.split_once(':') {
                let ratio = ratio
                    .parse::<f64>()
                    .ok()
                    .filter(|r| (1.0..=3.0).contains(r));
                if let Some(ratio) = ratio {
                    let ratio = Term::Ratio((ratio * 100.0).round() / 100.0);
                    self.wish(ratio, refusing, mode, or);
                    (refusing, or, soft_word_waits) = (false, false, false);
                    i += 1;
                    continue;
                }
            }
            if let Ok(n) = word.parse::<f64>() {
                let unit = words.get(i + 1).and_then(|u| per_unit(u));
                let Some((times, bitrate)) = unit else {
                    unknown.push(word);
                    i += 1;
                    continue;
                };
                i += 2;
                if let Some(after) = words.get(i).and_then(|w| bound_named(w)) {
                    bound = bound.or(Some(after));
                    i += 1;
                }
                self.in_doubt |= bound.is_none() && unknown.iter().any(&says_something);
                // "30 GB" means at most; "30 Mb/s" can mean anything.
                let bare = (!bitrate && !roughly && !refusing).then_some(Bound::AtMost);
                let term = bound.take().or(bare).zip(sensible(n * times));
                let term = term.map(|(bound, n)| match (bound, bitrate) {
                    (Bound::AtMost, false) => Term::MaxGb(n),
                    (Bound::AtLeast, false) => Term::MinGb(n),
                    (Bound::AtMost, true) => Term::MaxMbps(n),
                    (Bound::AtLeast, true) => Term::MinMbps(n),
                });
                match term {
                    Some(term) => {
                        if own_mode == Mode::Plain {
                            plain.push(self.out.wishes.len());
                        }
                        let required = own_mode != Mode::Soft;
                        self.out.wishes.push(Wish::new(term, false, required));
                    }
                    None => unknown.extend(&words[i - 2..i]),
                }
                (refusing, or, soft_word_waits) = (false, false, false);
                continue;
            }
            if let Some(named) = bound_named(word) {
                // "nothing over 20 GB", "no less than 10 GB"
                bound = Some(match (named, refusing) {
                    (Bound::AtMost, true) | (Bound::AtLeast, false) => Bound::AtLeast,
                    _ => Bound::AtMost,
                });
                refusing = false;
                i += 1;
                continue;
            }
            if let Some((term, long)) = self.term_at(&words[i..]) {
                let is_language = matches!(term, Term::Spoken(_) | Term::SpokenOriginal);
                if is_language && subtitles {
                    unknown.extend(&words[i..i + long]);
                } else {
                    self.in_doubt |= !refusing && unknown.iter().any(&says_something);
                    if mode == Mode::Plain && !(or && !refusing) {
                        plain.push(self.out.wishes.len());
                    }
                    self.wish(term, refusing, mode, or);
                    soft_word_waits = false;
                }
                // The refusal goes on only over an "or".
                let goes_on = matches!(words.get(i + long), Some(&"or" | &"nor"));
                refusing = refusing && goes_on;
                or = false;
                i += long;
                continue;
            }
            match word {
                "or" => or = true,
                "smallest" | "biggest" | "largest" if refusing => unknown.push(word),
                "smallest" => self.out.order = Some(Order::Smallest),
                "biggest" | "largest" => self.out.order = Some(Order::Largest),
                w if REFUSALS.contains(&w) => {
                    refusing = true;
                    or = false;
                }
                w if SOFT.contains(&w) => {
                    (mode, own_mode) = (Mode::Soft, Mode::Soft);
                    soft_word_waits = true;
                }
                w if DEMANDS.contains(&w) => {
                    (mode, own_mode) = (Mode::Demanded, Mode::Demanded);
                    soft_word_waits = false;
                }
                w if ROUGHLY.contains(&w) => roughly = true,
                w if FILLER.contains(&w) => {}
                w => unknown.push(w),
            }
            i += 1;
        }
        if self.in_doubt {
            let unsupported = vec![self.clause.text()];
            let nothing = Reading::default();
            return (
                Reading {
                    unsupported,
                    ..nothing
                },
                false,
            );
        }
        // "Atmos would be nice"
        if soft_word_waits {
            for &i in &plain {
                if let Some(wish) = self.out.wishes.get_mut(i) {
                    wish.required = false;
                }
            }
        }
        self.soft_ahead = mode == Mode::Soft && !soft_word_waits;
        let found = !self.out.wishes.is_empty() || self.out.order.is_some();
        if !found && !unknown.is_empty() && self.clause.words.iter().any(|w| w.len() > 2) {
            self.out.unsupported.push(self.clause.text());
        } else if unknown.iter().any(says_something) {
            self.out.unsupported.push(unknown.join(" "));
        } else if !found && (bound.is_some() || self.clause.has(REFUSALS)) {
            self.out.unsupported.push(self.clause.text());
        }
        (self.out, self.soft_ahead)
    }

    /// The thing the words start with, and how many of them name it.
    fn term_at(&self, words: &[&str]) -> Option<(Term, usize)> {
        let named = self.phrases.iter().find_map(|(name, term)| {
            let name: Vec<&str> = name.split(' ').collect();
            words.starts_with(&name).then(|| (term.clone(), name.len()))
        });
        named.or_else(|| {
            let word = words.first().filter(|w| w.len() > 3)?;
            let language = language_name(word);
            (!language.is_empty()).then(|| (Term::Spoken(language.into()), 1))
        })
    }

    fn wish(&mut self, term: Term, refused: bool, mode: Mode, or: bool) {
        let last = self.out.wishes.last_mut();
        if let Some(last) = last.filter(|w| or && !refused && !w.refused) {
            last.terms.push(term);
            return;
        }
        let wish = Wish::new(term, refused, mode != Mode::Soft);
        self.out.wishes.push(wish);
    }
}

fn bound_named(word: &str) -> Option<Bound> {
    if AT_MOST.contains(&word) {
        Some(Bound::AtMost)
    } else if AT_LEAST.contains(&word) {
        Some(Bound::AtLeast)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "+" required, "~" preferred, then what wasn't understood.
    fn said(text: &str) -> String {
        let got = read(text);
        let sign = |w: &Wish| if w.required { "+" } else { "~" };
        let wishes = got.wishes.iter().map(|w| sign(w).to_string() + &w.label());
        let mut parts: Vec<String> = wishes.collect();
        parts.extend(got.order.map(|o| format!("{o:?}")));
        parts.extend(got.unsupported.iter().map(|u| format!("?{u}")));
        parts.join(", ")
    }

    fn check(cases: &[(&str, &str)]) {
        for (text, wanted) in cases {
            assert_eq!(said(text), *wanted, "{text}");
        }
    }

    #[test]
    fn sizes_and_bitrates_keep_their_direction() {
        check(&[
            ("under 30 GB", "+Under 30 GB"),
            ("30gb", "+Under 30 GB"),
            ("at least 40 GB", "+At least 40 GB"),
            ("40 gigs or more", "+At least 40 GB"),
            (
                "minimum 15 GB maximum 35 GB",
                "+At least 15 GB, +Under 35 GB",
            ),
            ("between 10 and 20 GB", "+At least 10 GB, +Under 20 GB"),
            ("10-20gb, 4K", "+At least 10 GB, +Under 20 GB, +4K"),
            ("nothing over 20 GB", "+Under 20 GB"),
            ("no more than 12.5 GB", "+Under 12.5 GB"),
            ("no less than 10 gb", "+At least 10 GB"),
            ("under 700 MB", "+Under 0.7 GB"),
            ("at least 20 Mbps", "+At least 20 Mb/s"),
            ("bitrate above 25 Mb/s", "+At least 25 Mb/s"),
            ("15 mbit/s max", "+Under 15 Mb/s"),
            ("ideally under 20 GB", "~Under 20 GB"),
            // No direction: that isn't guessed.
            ("25 Mbps", "?25 mbps"),
            ("around 20 GB", "?around 20 gb"),
            ("under 20", "?under 20"),
        ]);
    }

    #[test]
    fn what_is_refused_is_never_wanted() {
        check(&[
            ("no 4K", "+No 4K"),
            ("4K but no remux", "+4K, +No Disc quality"),
            ("1080p not 4k", "+1080p, +No 4K"),
            ("no Hindi dub 1080p", "+No Hindi audio, +1080p"),
            ("no remux or web-dl", "+No Disc quality, +No WEB-DL"),
            ("no remux, 4K or 1080p", "+No Disc quality, ?4k or 1080p"),
            ("no 4K, HDR, or Atmos", "+No 4K, ?hdr, ?or atmos"),
            ("no 4K nor HDR", "+No 4K, +No HDR"),
            (
                "no remux, 4K and under 20 GB",
                "+No Disc quality, +4K, +Under 20 GB",
            ),
            ("anything but remux", "+No Disc quality"),
            ("HDR10, not dolby vision", "+HDR10, +No Dolby Vision"),
            (
                "1080p. No WEB. English",
                "+1080p, +No WEB-DL, +English audio",
            ),
            ("my TV can't do Dolby Vision", "+No Dolby Vision"),
            ("preferably no remux", "~No Disc quality"),
            ("prefer IMAX, no remux", "~Expanded IMAX, +No Disc quality"),
            // These can mean two things.
            ("kein Remux, 1080p", "+1080p, ?kein remux"),
            ("remux nahi chahiye", "?remux nahi chahiye"),
            ("mindestens 12 GB", "?mindestens 12 gb"),
            ("geen remux", "?geen remux"),
            ("no Hindi and Tamil", "+No Hindi audio, ?tamil"),
            ("I don't need 4K", "?i don't need 4k"),
        ]);
    }

    #[test]
    fn required_and_preferred_are_told_apart() {
        check(&[
            ("4K please", "+4K"),
            ("prefer IMAX", "~Expanded IMAX"),
            ("prefer IMAX, Atmos and 4K", "~Expanded IMAX, ~Atmos, ~4K"),
            ("Prefer IMAX, need 4K", "~Expanded IMAX, +4K"),
            ("prefer IMAX, under 30 GB", "~Expanded IMAX, +Under 30 GB"),
            ("Atmos would be nice, 1080p", "~Atmos, +1080p"),
            ("Dolby Vision if possible", "~Dolby Vision"),
            ("HDR only if it's there", "~HDR"),
            ("4K or 1080p", "+4K or 1080p"),
            ("blu-ray, or remux", "+Blu-ray or Disc quality"),
        ]);
    }

    #[test]
    fn what_isnt_known_is_told() {
        check(&[
            ("4K with a gaffer commentary", "+4K, ?gaffer commentary"),
            ("a director's commentary", "?a director's commentary"),
            ("English subtitles", "?english subtitles"),
            ("the smallest 4K one", "+4K, Smallest"),
            ("director's cut", "+Director's cut"),
            ("hello", "?hello"),
            ("", ""),
        ]);
    }
}
