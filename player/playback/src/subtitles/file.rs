//! Whole subtitle files (sidecars like `Movie.en.srt`): SRT, WebVTT and ASS/SSA, read in one
//! go into cues. Cleaning is shared with the in-container decoders, so a line looks the same
//! wherever it came from.

use super::text::{clean_ass, clean_html};
use super::{Body, Cue};
use shared::media::Codec;
use shared::time::Us;

/// Every cue in the file, in start order. Unknown formats give none.
pub fn parse(data: &[u8], codec: &Codec) -> Vec<Cue> {
    let text = decode(data);
    let mut cues = match codec {
        Codec::Srt | Codec::WebVtt => blocks(&text),
        Codec::Ass => ass(&text),
        _ => Vec::new(),
    };
    cues.sort_by_key(|c| c.start);
    cues
}

/// UTF-8 (with or without a BOM) or UTF-16 (Windows tools write it, with a BOM or not);
/// anything else is read as Latin-1, which older SRTs often are.
fn decode(data: &[u8]) -> String {
    if let Some(s) = utf16(data) {
        return s.replace("\r\n", "\n").replace('\r', "\n");
    }
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    match std::str::from_utf8(data) {
        Ok(s) => s.replace("\r\n", "\n").replace('\r', "\n"),
        Err(_) => data
            .iter()
            .map(|&b| b as char)
            .collect::<String>()
            .replace("\r\n", "\n"),
    }
}

/// UTF-16 text: from its byte-order mark, or (without one) from the zero bytes ASCII leaves
/// in every other place.
fn utf16(data: &[u8]) -> Option<String> {
    let (big, body) = match data {
        [0xFF, 0xFE, rest @ ..] => (false, rest),
        [0xFE, 0xFF, rest @ ..] => (true, rest),
        [a, 0, b, 0, ..] if *a != 0 && *b != 0 => (false, data),
        [0, a, 0, b, ..] if *a != 0 && *b != 0 => (true, data),
        _ => return None,
    };
    let units = body.as_chunks::<2>().0.iter().map(|u| {
        if big {
            u16::from_be_bytes(*u)
        } else {
            u16::from_le_bytes(*u)
        }
    });
    Some(
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

/// "01:02:03,456", "02:03.456", "1:02:03.45" → time.
fn clock(s: &str) -> Option<Us> {
    let s = s.trim();
    let (hms, frac) = match s.find([',', '.']) {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    };
    let parts: Vec<i64> = hms
        .split(':')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    // A damaged file's huge numbers make no time, rather than overflowing.
    let secs = match parts.as_slice() {
        [h, m, s] => h
            .checked_mul(3600)?
            .checked_add(m.checked_mul(60)?)?
            .checked_add(*s)?,
        [m, s] => m.checked_mul(60)?.checked_add(*s)?,
        _ => return None,
    };
    let digits: String = frac
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .take(6)
        .collect();
    let micros = if digits.is_empty() {
        0
    } else {
        digits.parse::<i64>().ok()? * 10i64.pow(6 - digits.len() as u32)
    };
    Some(Us(secs.checked_mul(1_000_000)?.checked_add(micros)?))
}

/// A "start --> end" line: the times, and whether WebVTT settings after it put the cue at the
/// top ("00:01.000 --> 00:02.000 line:0").
fn timing(line: &str) -> Option<(Us, Us, bool)> {
    let (a, b) = line.split_once("-->")?;
    let mut b = b.split_whitespace();
    let (start, end) = (clock(a)?, clock(b.next()?)?);
    let top = b.any(|s| s == "line:0" || s.starts_with("line:0%") || s.starts_with("line:1%"));
    Some((start, end, top))
}

/// SRT and WebVTT share a shape: a timing line, then the text up to a blank line (numbers,
/// cue ids and notes between cues are skipped). A file that leaves out the blank line before
/// the next cue still splits there, at its timing line.
fn blocks(text: &str) -> Vec<Cue> {
    struct Open<'a> {
        start: Us,
        end: Us,
        top: bool,
        lines: Vec<&'a str>,
    }
    let mut out = Vec::new();
    let mut push = |c: Open| {
        let top = c.top || c.lines.iter().any(|l| l.contains("{\\an8}"));
        let body = clean_html(&c.lines.join("\n"));
        let body = body.trim();
        if !body.is_empty() && c.end > c.start {
            out.push(Cue {
                start: c.start,
                end: c.end,
                body: Body::Text {
                    text: body.to_string(),
                    top,
                },
            });
        }
    };
    let mut open: Option<Open> = None;
    for line in text.lines() {
        if let Some((start, end, top)) = timing(line) {
            if let Some(mut c) = open.take() {
                // No blank line before this one: the SRT number above it is not text.
                if c.lines.last().is_some_and(|l| {
                    let l = l.trim();
                    !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit())
                }) {
                    c.lines.pop();
                }
                push(c);
            }
            open = Some(Open {
                start,
                end,
                top,
                lines: Vec::new(),
            });
        } else if line.trim().is_empty() {
            // Blocks end at a blank line, spaces on it or not.
            if let Some(c) = open.take() {
                push(c);
            }
        } else if let Some(c) = open.as_mut() {
            c.lines.push(line);
        }
    }
    if let Some(c) = open {
        push(c);
    }
    out
}

fn ass(text: &str) -> Vec<Cue> {
    let mut out = Vec::new();
    let mut events = false;
    // Default [Events] field order; a Format line overrides it.
    let mut fields: Vec<String> = [
        "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text",
    ]
    .map(String::from)
    .to_vec();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !events {
            continue;
        }
        if let Some(f) = line.strip_prefix("Format:") {
            fields = f
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect();
            continue;
        }
        let Some(d) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let vals: Vec<&str> = d.splitn(fields.len(), ',').collect();
        let get = |name: &str| {
            fields
                .iter()
                .position(|f| f == name)
                .and_then(|i| vals.get(i))
                .map(|s| s.trim())
        };
        let (Some(start), Some(end)) = (get("start").and_then(clock), get("end").and_then(clock))
        else {
            continue;
        };
        let raw = fields
            .iter()
            .position(|f| f == "text")
            .and_then(|i| vals.get(i))
            .copied()
            .unwrap_or("");
        let top = raw.contains("\\an8") || raw.contains("\\an7") || raw.contains("\\an9");
        let body = clean_ass(raw);
        let body = body.trim();
        if !body.is_empty() && end > start {
            out.push(Cue {
                start,
                end,
                body: Body::Text {
                    text: body.to_string(),
                    top,
                },
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_blocks_split_on_lines_with_spaces() {
        let cues = blocks(
            "1\n00:00:01,000 --> 00:00:02,000\nOne\n \n2\n00:00:03,000 --> 00:00:04,000\nTwo\n",
        );
        assert_eq!(cues.len(), 2);
    }

    fn texts(c: &[Cue]) -> Vec<(i64, i64, String, bool)> {
        c.iter()
            .map(|c| match &c.body {
                Body::Text { text, top } => (c.start.0 / 1000, c.end.0 / 1000, text.clone(), *top),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn srt() {
        let f = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\n<i>Hello</i>\r\nthere\r\n\r\n2\r\n00:01:00,000 --> 00:01:02,250\r\n{\\an8}Top\r\n\r\n";
        assert_eq!(
            texts(&parse(f.as_bytes(), &Codec::Srt)),
            vec![
                (1500, 3000, "<i>Hello</i>\nthere".into(), false),
                (60000, 62250, "Top".into(), true)
            ]
        );
    }

    #[test]
    fn webvtt() {
        let f = "WEBVTT\n\nNOTE made up\n\nintro\n00:01.000 --> 00:02.500 line:0\nHi &amp; bye\n\n01:00:00.000 --> 01:00:01.000\nLate\n";
        assert_eq!(
            texts(&parse(f.as_bytes(), &Codec::WebVtt)),
            vec![
                (1000, 2500, "Hi & bye".into(), true),
                (3_600_000, 3_601_000, "Late".into(), false)
            ]
        );
    }

    #[test]
    fn ass_events() {
        let f = "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:02.00,0:00:04.50,Default,,0,0,0,,{\\i1}One, two{\\i0}\\Nthree\n";
        assert_eq!(
            texts(&parse(f.as_bytes(), &Codec::Ass)),
            vec![(2000, 4500, "<i>One, two</i>\nthree".into(), false)]
        );
    }

    #[test]
    fn srt_without_blank_lines_between_cues() {
        let f =
            "1\n00:00:01,000 --> 00:00:02,000\nOne\n2\n00:00:03,000 --> 00:00:04,000\nTwo\nlines\n";
        assert_eq!(
            texts(&parse(f.as_bytes(), &Codec::Srt)),
            vec![
                (1000, 2000, "One".into(), false),
                (3000, 4000, "Two\nlines".into(), false)
            ]
        );
    }

    #[test]
    fn utf16_srt() {
        let f = "1\r\n00:00:01,000 --> 00:00:02,000\r\nCafé ♪\r\n";
        let le: Vec<u8> = f.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let be: Vec<u8> = f.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        for data in [
            [&[0xFF, 0xFE][..], &le].concat(),
            [&[0xFE, 0xFF][..], &be].concat(),
            le,
        ] {
            let cues = texts(&parse(&data, &Codec::Srt));
            assert_eq!(cues, vec![(1000, 2000, "Café ♪".into(), false)]);
        }
    }

    #[test]
    fn webvtt_inline_times_are_not_text() {
        let f =
            "WEBVTT\n\n00:01.000 --> 00:04.000\nNever <00:02.000>gonna <00:03.000><c>give</c>\n";
        assert_eq!(
            texts(&parse(f.as_bytes(), &Codec::WebVtt))[0].2,
            "Never gonna give"
        );
    }

    #[test]
    fn huge_times_are_no_times() {
        assert_eq!(clock("9999999999999999:00:00,000"), None);
        assert_eq!(clock("00:00:9223372036854775807"), None);
        assert_eq!(clock("01:02:03,456"), Some(Us(3_723_456_000)));
    }

    #[test]
    fn latin1() {
        let f = b"1\n00:00:01,000 --> 00:00:02,000\nCaf\xe9\n";
        assert_eq!(texts(&parse(f, &Codec::Srt))[0].2, "Café");
    }
}
