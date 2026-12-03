//! Reading titles, years, seasons and episode numbers out of library names, exactly as the Go
//! engine does (`engine/catalog.go`, `engine/naming.go`), written without regular expressions.

/// Go's `\b` word characters (ASCII).
fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A word boundary before index `i` that starts a word.
fn starts_word(s: &[u8], i: usize) -> bool {
    i == 0 || !word(s[i - 1])
}

/// The length of the run of ASCII digits starting at `i`.
fn digits(s: &[u8], i: usize) -> usize {
    s[i.min(s.len())..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count()
}

fn num(s: &[u8], i: usize, n: usize) -> i32 {
    std::str::from_utf8(&s[i..i + n])
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(0)
}

fn ci_at(s: &[u8], i: usize, lit: &str) -> bool {
    s.get(i..i + lit.len())
        .is_some_and(|t| t.eq_ignore_ascii_case(lit.as_bytes()))
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// `Title (2024)` → ("Title", 2024); anything else → (name, 0).
pub fn split_title_year(name: &str) -> (String, i32) {
    let t = name.trim_end_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let b = t.as_bytes();
    if b.len() >= 6 && b[b.len() - 1] == b')' && b[b.len() - 6] == b'(' {
        let y = &b[b.len() - 5..b.len() - 1];
        if y.iter().all(u8::is_ascii_digit) {
            let title =
                t[..t.len() - 6].trim_end_matches(|c: char| c.is_ascii() && is_space(c as u8));
            return (title.to_string(), num(y, 0, 4));
        }
    }
    (name.to_string(), 0)
}

/// `Season 01`, `Series 2`, `S3` → the season number.
pub fn season_dir(name: &str) -> Option<i32> {
    let b = name.as_bytes();
    for pre in ["season", "series", "s"] {
        if !ci_at(b, 0, pre) {
            continue;
        }
        let mut i = pre.len();
        while i < b.len() && is_space(b[i]) {
            i += 1;
        }
        let n = digits(b, i);
        if (1..=3).contains(&n) && i + n == b.len() {
            return Some(num(b, i, n));
        }
    }
    None
}

/// `[ -]?` at `i`: the positions after it, the longer first.
fn opt_sep(s: &[u8], i: usize) -> impl Iterator<Item = usize> {
    let sep = s.get(i).is_some_and(|&c| c == b' ' || c == b'-');
    sep.then_some(i + 1).into_iter().chain(std::iter::once(i))
}

/// Season and episode from a file name; `named` when the season came from the name
/// (S00 specials included). See `epParts` in `engine/naming.go`.
pub fn ep_parts(name: &str) -> (i32, i32, bool) {
    let s: Vec<u8> = name
        .bytes()
        .map(|c| if c == b'.' || c == b'_' { b' ' } else { c })
        .collect();
    let s = &s[..];
    // \bS(\d{1,3})[ -]?(?:EP|E)[ -]?(\d{1,3})
    for i in 0..s.len() {
        if !(s[i] == b'S' || s[i] == b's') || !starts_word(s, i) {
            continue;
        }
        let n = digits(s, i + 1);
        if !(1..=3).contains(&n) {
            continue;
        }
        for j in opt_sep(s, i + 1 + n) {
            if !(s.get(j).is_some_and(|c| c.eq_ignore_ascii_case(&b'e'))) {
                continue;
            }
            let after_e = if ci_at(s, j + 1, "p") { j + 2 } else { j + 1 };
            for k in opt_sep(s, after_e) {
                let m = digits(s, k);
                if m >= 1 {
                    let a = num(s, i + 1, n);
                    let b = num(s, k, m.min(3));
                    if a >= 100 {
                        return (a / 100, b, false);
                    }
                    return (a, b, true);
                }
            }
        }
    }
    // \bSeason[ -]+(\d{1,2})[ -]+(?:Episode|Ep|E)[ -]?(\d{1,3})\b
    for i in 0..s.len() {
        if !ci_at(s, i, "season") || !starts_word(s, i) {
            continue;
        }
        let mut j = i + 6;
        let j0 = j;
        while s.get(j).is_some_and(|&c| c == b' ' || c == b'-') {
            j += 1;
        }
        let n = digits(s, j);
        if j == j0 || !(1..=2).contains(&n) {
            continue;
        }
        let mut k = j + n;
        let k0 = k;
        while s.get(k).is_some_and(|&c| c == b' ' || c == b'-') {
            k += 1;
        }
        if k == k0 {
            continue;
        }
        if let Some(e) = episode_word(s, k) {
            return (num(s, j, n), e, true);
        }
    }
    // \b(\d{1,2})x(\d{1,3})\b
    for i in 0..s.len() {
        if !starts_word(s, i) {
            continue;
        }
        let n = digits(s, i);
        if !(1..=2).contains(&n) || s.get(i + n) != Some(&b'x') {
            continue;
        }
        let m = digits(s, i + n + 1);
        if (1..=3).contains(&m) && s.get(i + n + 1 + m).is_none_or(|&c| !word(c)) {
            return (num(s, i, n), num(s, i + n + 1, m), true);
        }
    }
    // \b(?:Episode|Ep|E)[ -]?(\d{1,3})\b
    for i in 0..s.len() {
        if starts_word(s, i) {
            if let Some(e) = episode_word(s, i) {
                return (0, e, false);
            }
        }
    }
    (0, 0, false)
}

/// `(?:Episode|Ep|E)[ -]?(\d{1,3})\b` at `i`.
fn episode_word(s: &[u8], i: usize) -> Option<i32> {
    for w in ["episode", "ep", "e"] {
        if !ci_at(s, i, w) {
            continue;
        }
        for k in opt_sep(s, i + w.len()) {
            let m = digits(s, k);
            if (1..=3).contains(&m) && s.get(k + m).is_none_or(|&c| !word(c)) {
                return Some(num(s, k, m));
            }
        }
    }
    None
}

/// Drops characters a file name can't hold, trims and squeezes spaces (`clean` in Go).
pub fn clean(s: &str) -> String {
    let kept: String = s
        .chars()
        .filter(|&c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && c >= ' ')
        .collect();
    let t = kept.trim_matches(|c| matches!(c, ' ' | '.' | '-' | '_'));
    let mut out = String::with_capacity(t.len());
    let mut space = false;
    for c in t.chars() {
        if c == ' ' {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

/// Lower-case, a leading "the/a/an " dropped: how titles sort.
pub fn sort_key(t: &str) -> String {
    let t = t.to_lowercase();
    for a in ["the ", "a ", "an "] {
        if t.len() > a.len() && t.starts_with(a) {
            return t[a.len()..].to_string();
        }
    }
    t
}

/// Lower-case words split by anything not a letter or digit (search).
pub fn norm_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut gap = false;
    for c in s.to_lowercase().chars() {
        if c.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

const LANGS: &[(&str, &str)] = &[
    ("en", "English"),
    ("eng", "English"),
    ("hi", "Hindi"),
    ("hin", "Hindi"),
    ("ko", "Korean"),
    ("kor", "Korean"),
    ("es", "Spanish"),
    ("spa", "Spanish"),
    ("fr", "French"),
    ("fre", "French"),
    ("fra", "French"),
    ("de", "German"),
    ("ger", "German"),
    ("deu", "German"),
    ("ja", "Japanese"),
    ("jpn", "Japanese"),
    ("it", "Italian"),
    ("ita", "Italian"),
    ("pt", "Portuguese"),
    ("por", "Portuguese"),
    ("zh", "Chinese"),
    ("chi", "Chinese"),
    ("zho", "Chinese"),
    ("ar", "Arabic"),
    ("ara", "Arabic"),
    ("ru", "Russian"),
    ("rus", "Russian"),
    ("ta", "Tamil"),
    ("tam", "Tamil"),
    ("te", "Telugu"),
    ("tel", "Telugu"),
    ("ur", "Urdu"),
    ("urd", "Urdu"),
    ("nl", "Dutch"),
    ("dut", "Dutch"),
    ("nld", "Dutch"),
    ("sv", "Swedish"),
    ("swe", "Swedish"),
    ("da", "Danish"),
    ("dan", "Danish"),
    ("no", "Norwegian"),
    ("nor", "Norwegian"),
    ("fi", "Finnish"),
    ("fin", "Finnish"),
    ("pl", "Polish"),
    ("pol", "Polish"),
    ("tr", "Turkish"),
    ("tur", "Turkish"),
    ("th", "Thai"),
    ("tha", "Thai"),
    ("ml", "Malayalam"),
    ("mal", "Malayalam"),
    ("bn", "Bengali"),
    ("ben", "Bengali"),
    ("pa", "Punjabi"),
    ("pan", "Punjabi"),
];

/// The English name of a language code ("en", "eng", "pt-BR"), "" when unknown.
pub fn lang_name(code: &str) -> &'static str {
    let c = code.to_lowercase();
    let find = |k: &str| LANGS.iter().find(|(c, _)| *c == k).map_or("", |(_, n)| n);
    let n = find(&c);
    if !n.is_empty() {
        return n;
    }
    for sep in ['-', '_'] {
        if let Some((base, _)) = c.split_once(sep) {
            return find(base);
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_years() {
        assert_eq!(split_title_year("A Film (2024)"), ("A Film".into(), 2024));
        assert_eq!(split_title_year("A Film  (2024) "), ("A Film".into(), 2024));
        assert_eq!(split_title_year("(2024)"), ("".into(), 2024));
        assert_eq!(split_title_year("No Year"), ("No Year".into(), 0));
        assert_eq!(split_title_year("Odd (24)"), ("Odd (24)".into(), 0));
    }

    #[test]
    fn season_folders() {
        assert_eq!(season_dir("Season 01"), Some(1));
        assert_eq!(season_dir("season12"), Some(12));
        assert_eq!(season_dir("Series 3"), Some(3));
        assert_eq!(season_dir("S04"), Some(4));
        assert_eq!(season_dir("Season 1234"), None);
        assert_eq!(season_dir("Specials"), None);
        assert_eq!(season_dir("Season 1 extra"), None);
    }

    #[test]
    fn episode_numbers_as_go_reads_them() {
        assert_eq!(ep_parts("Show - S01E02"), (1, 2, true));
        assert_eq!(ep_parts("show.s02e10.1080p"), (2, 10, true));
        assert_eq!(ep_parts("Show S01 E03"), (1, 3, true));
        assert_eq!(ep_parts("Show S1-EP4"), (1, 4, true));
        assert_eq!(ep_parts("Show S00E01"), (0, 1, true));
        assert_eq!(ep_parts("Show S101E05"), (1, 5, false));
        assert_eq!(ep_parts("Show S01E0234"), (1, 23, true));
        assert_eq!(ep_parts("Show Season 2 Episode 7"), (2, 7, true));
        assert_eq!(ep_parts("Show 3x09"), (3, 9, true));
        assert_eq!(ep_parts("Show 123x09"), (0, 0, false));
        assert_eq!(ep_parts("Show Episode 12"), (0, 12, false));
        assert_eq!(ep_parts("Show Ep05"), (0, 5, false));
        assert_eq!(ep_parts("Show E1234"), (0, 0, false));
        assert_eq!(ep_parts("XS01E02"), (0, 0, false));
        assert_eq!(ep_parts("Pilot"), (0, 0, false));
    }

    #[test]
    fn small_helpers() {
        assert_eq!(clean("  a:b  c?. "), "ab c");
        assert_eq!(clean("_x_"), "x");
        assert_eq!(sort_key("The Wire"), "wire");
        assert_eq!(sort_key("The"), "the");
        assert_eq!(norm_title("  Mr. Robot: S1!"), "mr robot s1");
        assert_eq!(lang_name("ENG"), "English");
        assert_eq!(lang_name("pt-BR"), "Portuguese");
        assert_eq!(lang_name("forced"), "");
    }
}
