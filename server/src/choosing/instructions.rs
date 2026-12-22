//! Turns what somebody writes ("prefer IMAX, must be under 30 GB") into preferences: by the
//! AI when it may, else by the words this server knows. Either way the person checks them
//! before they are saved, and only the preferences count, never the sentence.

use crate::choosing::cap;
use crate::choosing::preferences::{Prefs, Rule, CRITERIA, NOTE_MAX};
use crate::library::names::language_name;
use shared::json::Value;

/// The longest part shown that nobody understood, and how many of them.
const PART_MAX: usize = 60;
const PARTS: usize = 3;

pub struct Understood {
    pub prefs: Prefs,
    /// Parts nobody could turn into a preference.
    pub unsupported: Vec<String>,
    /// "ai" or "basic".
    pub source: &'static str,
    /// One line for the person, e.g. that the AI couldn't be reached.
    pub notice: &'static str,
}

/// What the AI is told: the values there are, nothing about the library.
const PROMPT: &str = r#"Turn a person's release preference into JSON criteria. Only use these keys and values: framing: original|imax|open_matte|ratio (param like "1.90"); picture: 4k|1080p|disc; hdr: hdr|dv|hdr10|sdr; language: english|original|other (param: language name); audio: lossless|atmos; size: max (param: gigabytes). Each present key is {"value":...,"required":true|false,"param":""}. required is true only when the person says require, must, only or need. Leave out keys the text does not mention. Never add facts about any film. Put parts you cannot map into "unsupported" (short phrases). Reply with JSON only: {"framing":...,"unsupported":[]}"#;

/// `ai` answers a prompt and a text with JSON.
pub fn understand(
    text: &str,
    ai: Option<impl Fn(&str, &str) -> Result<Value, String>>,
) -> Understood {
    let text = cap(text, NOTE_MAX);
    let mut notice = "";
    if let Some(ask) = ai.filter(|_| !text.is_empty()) {
        match ask(PROMPT, &text) {
            Ok(said) => {
                let by_ai = from_ai(&said, &text);
                if !by_ai.prefs.rules.is_empty() || !by_ai.unsupported.is_empty() {
                    return by_ai;
                }
                notice = "The AI found nothing to set. Used basic matching.";
            }
            Err(_) => notice = "The AI couldn't be reached. Used basic matching.",
        }
    }
    Understood {
        notice,
        ..by_known_words(&text)
    }
}

/// Only choices that exist survive.
fn from_ai(said: &Value, text: &str) -> Understood {
    let rule = |key: &str| Rule::read(key, said.get(key)?).ok()?;
    let rules = CRITERIA.iter().filter_map(|(key, _)| {
        let rule = rule(key).filter(|r| r.value != "any")?;
        Some((key.to_string(), rule))
    });
    let parts = said.get("unsupported").map(Value::arr).unwrap_or_default();
    let parts = parts.iter().filter_map(Value::str);
    Understood {
        prefs: Prefs {
            rules: rules.collect(),
            note: text.into(),
            ..Prefs::default()
        },
        unsupported: parts
            .map(|p| cap(p, PART_MAX))
            .filter(|p| !p.is_empty())
            .take(PARTS)
            .collect(),
        source: "ai",
        notice: "",
    }
}

/// The words this server knows: the criterion they are about, the choice they mean, the one
/// they mean after "no" ("" for none), and the words.
const KNOWN: &[(&str, &str, &str, &str)] = &[
    ("framing", "imax", "original", "imax"),
    ("framing", "open_matte", "original", "open matte"),
    (
        "framing",
        "original",
        "",
        "original framing|original aspect",
    ),
    ("framing", "original", "", "theatrical framing"),
    ("picture", "4k", "", "4k|2160p|uhd"),
    ("picture", "1080p", "", "1080p"),
    ("picture", "disc", "", "remux|disc quality|blu-ray quality"),
    ("hdr", "dv", "hdr10", "dolby vision|dv|dovi"),
    ("hdr", "sdr", "hdr", "sdr"),
    ("hdr", "hdr10", "", "hdr10|hdr10+"),
    ("hdr", "hdr", "sdr", "hdr"),
    (
        "language",
        "original",
        "",
        "original language|original audio",
    ),
    ("audio", "lossless", "", "lossless|truehd|dts-hd|flac"),
    ("audio", "atmos", "", "atmos"),
];
const DEMANDS: &str = "require|required|must|only|need|needs|has to";
const REFUSALS: &str = "no|avoid|not|without|skip";

fn by_known_words(text: &str) -> Understood {
    let mut prefs = Prefs {
        note: text.into(),
        ..Prefs::default()
    };
    let mut unsupported = Vec::new();
    // Not at every dot: there are some inside numbers.
    let lower = text.to_ascii_lowercase().replace(". ", ",");
    let clauses = lower
        .split([',', ';', '\n'])
        .flat_map(|c| c.split(" and "))
        .flat_map(|c| c.split(" but "));
    for clause in clauses {
        let rules = read_clause(clause);
        let says_something = |w: &str| w.len() > 2 || w.contains(char::is_numeric);
        if rules.is_empty() && clause.split_whitespace().any(says_something) {
            unsupported.push(cap(clause, PART_MAX));
        }
        prefs.rules.extend(rules);
    }
    unsupported.truncate(PARTS);
    Understood {
        prefs,
        unsupported,
        source: "basic",
        notice: "",
    }
}

fn read_clause(clause: &str) -> Vec<(String, Rule)> {
    let words = clause.replace(['(', ')', '!', '?', '"'], " ");
    let words = format!(" {} ", words.trim_end_matches('.'));
    let says = |any: &str| any.split('|').any(|w| words.contains(&format!(" {w} ")));
    let (required, refused) = (says(DEMANDS), says(REFUSALS));
    let mut rules: Vec<(String, Rule)> = Vec::new();
    // The first thing said about a criterion counts.
    let mut set = |key: &str, value: &str, param: String| {
        if !value.is_empty() && !rules.iter().any(|(k, _)| k == key) {
            let value = value.into();
            let rule = Rule {
                value,
                required,
                param,
            };
            rules.push((key.into(), rule));
        }
    };
    for (key, value, after_no, names) in KNOWN {
        if says(names) {
            set(key, if refused { after_no } else { value }, String::new());
        }
    }
    let before = |sign: &str| last_number(words.split_once(sign)?.0);
    if let Some(ratio) = before(":1").filter(|r| (1.0..=3.0).contains(r)) {
        set("framing", "ratio", format!("{ratio:.2}"));
    }
    if let Some(gb) = before("gb").or_else(|| before(" gig")).filter(|&n| n > 0.0) {
        set("size", "max", ((gb * 10.0).round() / 10.0).to_string());
    }
    let language = words
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| w.len() > 3)
        .map(language_name)
        .find(|name| !name.is_empty());
    match language {
        Some(_) if refused => {}
        Some("English") => set("language", "english", String::new()),
        Some(name) => set("language", "other", name.into()),
        None => {}
    }
    rules
}

/// The number `s` ends with.
fn last_number(s: &str) -> Option<f64> {
    let s = s.trim_end();
    let digits = s.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    s[digits.len()..].parse().ok()
}

impl Understood {
    pub fn to_json(&self) -> Value {
        let parts = self.unsupported.iter().map(|p| Value::from(p.as_str()));
        let mut o = Value::obj();
        o.push("prefs", self.prefs.to_json());
        o.push("unsupported", parts.collect::<Vec<_>>());
        o.push("source", self.source);
        if !self.notice.is_empty() {
            o.push("notice", self.notice);
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::json;

    #[test]
    fn known_words_become_preferences_and_the_rest_is_told() {
        let text =
            "Prefer IMAX and require English audio, under 30 GB; and a director's commentary";
        let got = by_known_words(text);
        let r = &got.prefs.rules;
        assert!(r["framing"].value == "imax" && !r["framing"].required);
        assert!(r["language"].value == "english" && r["language"].required);
        assert_eq!(r["size"].param, "30");
        assert_eq!(got.unsupported, ["a director's commentary"]);
        let r = by_known_words("must have Hindi audio, no HDR").prefs.rules;
        assert_eq!(r["language"].param, "Hindi");
        assert_eq!(r["hdr"].value, "sdr");
        // What isn't wanted is never set as wanted.
        let got = by_known_words("no 4k, avoid Hindi, 2.39:1");
        let r = got.prefs.rules;
        assert_eq!(r.len(), 1);
        assert_eq!(r["framing"].param, "2.39");
        assert_eq!(got.unsupported, ["no 4k", "avoid hindi"]);
    }

    #[test]
    fn ai_answers_are_checked_and_there_is_a_way_without_it() {
        let said = format!(
            r#"{{"framing":{{"value":"imax","required":false}},"hdr":{{"value":"ultra"}},"picture":{{"value":"4k","required":true}},"unsupported":["{}"]}}"#,
            "x ".repeat(200)
        );
        let ai = |_: &str, _: &str| json::parse(&said);
        let got = understand("Prefer IMAX, need 4K", Some(ai));
        assert_eq!(got.source, "ai");
        assert_eq!(got.prefs.rules.len(), 2, "an unknown value is dropped");
        assert!(got.unsupported[0].chars().count() <= PART_MAX);
        let down = |_: &str, _: &str| Err("timeout".to_string());
        let got = understand("Prefer IMAX", Some(down));
        assert_eq!(got.source, "basic");
        assert_eq!(got.prefs.rules["framing"].value, "imax");
        assert!(got.notice.contains("couldn't be reached"));
    }
}
