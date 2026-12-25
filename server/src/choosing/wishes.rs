//! What one search is for: everything a release has to have, should have or must not have,
//! from the saved preferences and from what somebody typed for this one search.

use crate::choosing::preferences::{Prefs, Rule};

/// One thing a release can have.
#[derive(Clone, Debug, PartialEq)]
pub enum Term {
    Imax,
    OpenMatte,
    OriginalFraming,
    Ratio(f64),
    Extended,
    DirectorsCut,
    Theatrical,
    /// "4K", "1080p" or "720p".
    Resolution(&'static str),
    Remux,
    BluRay,
    WebDl,
    Hdr,
    DolbyVision,
    Hdr10,
    Sdr,
    /// By its English name.
    Spoken(String),
    SpokenOriginal,
    Lossless,
    Atmos,
    MaxGb(f64),
    MinGb(f64),
    MaxMbps(f64),
    MinMbps(f64),
}

/// Something wanted: one of `terms`, or none of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Wish {
    pub terms: Vec<Term>,
    pub refused: bool,
    /// A release that doesn't meet it is never recommended.
    pub required: bool,
}

/// When the size itself decides among those that will do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Smallest,
    Largest,
}

impl Order {
    pub fn name(self) -> &'static str {
        match self {
            Order::Smallest => "smallest",
            Order::Largest => "largest",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Order::Smallest => "The smallest",
            Order::Largest => "The largest",
        }
    }
}

/// The sizes and bitrates that mean something.
pub fn sensible(n: f64) -> Option<f64> {
    let n = (n * 10.0).round() / 10.0;
    (0.1..=2000.0).contains(&n).then_some(n)
}

impl Term {
    /// The criterion it belongs to, as the page knows them.
    pub fn key(&self) -> &'static str {
        match self {
            Term::Imax | Term::OpenMatte | Term::OriginalFraming | Term::Ratio(_) => "framing",
            Term::Extended | Term::DirectorsCut | Term::Theatrical => "edition",
            Term::Resolution(_) | Term::Remux | Term::BluRay | Term::WebDl => "picture",
            Term::Hdr | Term::DolbyVision | Term::Hdr10 | Term::Sdr => "hdr",
            Term::Spoken(_) | Term::SpokenOriginal => "language",
            Term::Lossless | Term::Atmos => "audio",
            Term::MaxGb(_) | Term::MinGb(_) => "size",
            Term::MaxMbps(_) | Term::MinMbps(_) => "bitrate",
        }
    }

    pub fn label(&self) -> String {
        let label = match self {
            Term::Imax => "Expanded IMAX",
            Term::OpenMatte => "Open matte",
            Term::OriginalFraming => "Original framing",
            Term::Ratio(ratio) => return format!("{ratio:.2}:1 framing"),
            Term::Extended => "Extended cut",
            Term::DirectorsCut => "Director's cut",
            Term::Theatrical => "Theatrical cut",
            Term::Resolution(name) => name,
            Term::Remux => "Disc quality",
            Term::BluRay => "Blu-ray",
            Term::WebDl => "WEB-DL",
            Term::Hdr => "HDR",
            Term::DolbyVision => "Dolby Vision",
            Term::Hdr10 => "HDR10",
            Term::Sdr => "SDR",
            Term::Spoken(language) => return format!("{language} audio"),
            Term::SpokenOriginal => "Original-language audio",
            Term::Lossless => "Lossless audio",
            Term::Atmos => "Atmos",
            Term::MaxGb(gb) => return format!("Under {gb} GB"),
            Term::MinGb(gb) => return format!("At least {gb} GB"),
            Term::MaxMbps(mbps) => return format!("Under {mbps} Mb/s"),
            Term::MinMbps(mbps) => return format!("At least {mbps} Mb/s"),
        };
        label.into()
    }

    /// Both answer the same question, so that the later one counts.
    fn instead_of(&self, other: &Term) -> bool {
        let question = |t: &Term| match t {
            Term::Resolution(_) => "resolution",
            Term::Lossless => "lossless",
            Term::MaxGb(_) => "max gb",
            Term::MaxMbps(_) => "max mbps",
            other => other.key(),
        };
        match (self, other) {
            // At least 40 GB can't be had under 30.
            (Term::MinGb(least), Term::MaxGb(most)) => least > most,
            _ => question(self) == question(other),
        }
    }

    /// Whoever refuses this refuses `other` too.
    pub fn includes(&self, other: &Term) -> bool {
        self == other || (*self == Term::Hdr && matches!(other, Term::DolbyVision | Term::Hdr10))
    }

    /// The preference a saved rule states.
    fn of_rule(key: &str, rule: &Rule) -> Option<Term> {
        let number = || rule.param.parse().ok();
        Some(match (key, rule.value.as_str()) {
            ("framing", "imax") => Term::Imax,
            ("framing", "open_matte") => Term::OpenMatte,
            ("framing", "original") => Term::OriginalFraming,
            ("framing", "ratio") => Term::Ratio(number()?),
            ("picture", "4k") => Term::Resolution("4K"),
            ("picture", "1080p") => Term::Resolution("1080p"),
            ("picture", "disc") => Term::Remux,
            ("hdr", "hdr") => Term::Hdr,
            ("hdr", "dv") => Term::DolbyVision,
            ("hdr", "hdr10") => Term::Hdr10,
            ("hdr", "sdr") => Term::Sdr,
            ("language", "english") => Term::Spoken("English".into()),
            ("language", "original") => Term::SpokenOriginal,
            ("language", "other") => Term::Spoken(rule.param.clone()),
            ("audio", "lossless") => Term::Lossless,
            ("audio", "atmos") => Term::Atmos,
            ("size", "max") => Term::MaxGb(number()?),
            _ => return None,
        })
    }
}

impl Wish {
    pub fn new(term: Term, refused: bool, required: bool) -> Wish {
        Wish {
            terms: vec![term],
            refused,
            required,
        }
    }

    /// The criterion it is about. What is refused has a name of its own: the page takes a
    /// met "framing" for IMAX.
    pub fn key(&self) -> &'static str {
        match self.terms.first() {
            Some(term) if !self.refused => term.key(),
            _ => "avoid",
        }
    }

    pub fn about_framing(&self) -> bool {
        self.terms.iter().any(|t| t.key() == "framing")
    }

    pub fn label(&self) -> String {
        let names: Vec<String> = self.terms.iter().map(Term::label).collect();
        let names = names.join(" or ");
        if self.refused {
            format!("No {names}")
        } else {
            names
        }
    }

    /// As a saved rule says it: the criterion and the rule. None when none can.
    pub fn as_rule(&self) -> Option<(&'static str, Rule)> {
        let [term] = self.terms.as_slice() else {
            return None;
        };
        let (value, param) = match (term, self.refused) {
            (Term::Imax, false) => ("imax", String::new()),
            (Term::OpenMatte, false) => ("open_matte", String::new()),
            (Term::OriginalFraming, false) => ("original", String::new()),
            (Term::Ratio(ratio), false) => ("ratio", format!("{ratio:.2}")),
            (Term::Resolution("4K"), false) => ("4k", String::new()),
            (Term::Resolution("1080p"), false) => ("1080p", String::new()),
            (Term::Remux, false) => ("disc", String::new()),
            (Term::Hdr, false) => ("hdr", String::new()),
            (Term::Hdr, true) | (Term::Sdr, false) => ("sdr", String::new()),
            (Term::DolbyVision, false) => ("dv", String::new()),
            (Term::Hdr10, false) => ("hdr10", String::new()),
            (Term::Spoken(l), false) if l == "English" => ("english", String::new()),
            (Term::Spoken(l), false) => ("other", l.clone()),
            (Term::SpokenOriginal, false) => ("original", String::new()),
            (Term::Lossless, false) => ("lossless", String::new()),
            (Term::Atmos, false) => ("atmos", String::new()),
            (Term::MaxGb(gb), false) => ("max", gb.to_string()),
            _ => return None,
        };
        let rule = Rule {
            value: value.into(),
            required: self.required,
            param,
        };
        Some((term.key(), rule))
    }
}

/// What the saved preferences ask for, and on top of them what was typed for this search.
/// Typed words replace a saved preference about the same thing, but a mere "prefer" doesn't
/// lift a requirement.
pub fn all(saved: &Prefs, typed: &[Wish]) -> Vec<Wish> {
    let mut wishes: Vec<Wish> = saved
        .rules
        .iter()
        .filter_map(|(key, rule)| {
            let term = Term::of_rule(key, rule)?;
            Some(Wish::new(term, false, rule.required))
        })
        .collect();
    wishes.retain(|old| {
        let replaced = |new: &Wish| {
            let same = |new_term: &Term, old_term: &Term| match new.refused {
                true => new_term.includes(old_term),
                false => new_term.instead_of(old_term),
            };
            let about_it = |t| old.terms.iter().any(|o| same(t, o));
            (new.required || !old.required) && new.terms.iter().any(about_it)
        };
        !typed.iter().any(replaced)
    });
    wishes.extend(typed.iter().cloned());
    wishes
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::json;

    fn labels(saved: &str, typed: &[Wish]) -> String {
        let saved = Prefs::from_json(&json::parse(saved).unwrap()).unwrap();
        let all = all(&saved, typed);
        let labels: Vec<String> = all.iter().map(Wish::label).collect();
        labels.join(", ")
    }

    #[test]
    fn typed_words_replace_only_what_they_are_about() {
        let saved = r#"{"picture":{"value":"disc","required":true},"hdr":{"value":"dv"},"size":{"value":"max","param":"30","required":true}}"#;
        let must = |t| Wish::new(t, false, true);
        let four = must(Term::Resolution("4K"));
        let kept = "Dolby Vision, Disc quality, Under 30 GB, 4K";
        assert_eq!(labels(saved, &[four]), kept);
        let smaller = must(Term::MaxGb(10.0));
        let kept = "Dolby Vision, Disc quality, Under 10 GB";
        assert_eq!(labels(saved, &[smaller]), kept);
        // One can't be had with the other.
        let larger = must(Term::MinGb(40.0));
        let kept = "Dolby Vision, Disc quality, At least 40 GB";
        assert_eq!(labels(saved, &[larger]), kept);
        let no_hdr = Wish::new(Term::Hdr, true, true);
        let kept = "Disc quality, Under 30 GB, No HDR";
        assert_eq!(labels(saved, &[no_hdr]), kept);
        // A mere wish doesn't lift a requirement.
        let maybe = Wish::new(Term::MaxGb(50.0), false, false);
        assert!(labels(saved, &[maybe]).contains("Under 30 GB"));
    }
}
