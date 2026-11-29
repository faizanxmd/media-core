//! Text subtitles: SRT and WebVTT packets (one cue's text each) and ASS/SSA events.

use super::{Body, Cue, Decoder, Item};
use crate::media::Packet;
use crate::time::Us;

/// When a file gives no duration.
const DEFAULT_LEN: Us = Us::from_secs(4);

fn cue(p: &Packet, text: String, top: bool) -> Vec<Item> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Vec::new();
    }
    let end = p.pts + p.duration.filter(|d| d.0 > 0).unwrap_or(DEFAULT_LEN);
    vec![Item::Cue(Cue {
        start: p.pts,
        end,
        body: Body::Text { text, top },
    })]
}

pub struct Plain;

impl Decoder for Plain {
    fn decode(&mut self, p: &Packet) -> Vec<Item> {
        let raw = String::from_utf8_lossy(&p.data);
        let top = raw.contains("{\\an8}");
        cue(p, clean_html(&raw), top)
    }
}

pub struct Ass;

impl Decoder for Ass {
    fn decode(&mut self, p: &Packet) -> Vec<Item> {
        // Matroska ASS: ReadOrder, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text.
        let raw = String::from_utf8_lossy(&p.data);
        let text = raw.splitn(9, ',').nth(8).unwrap_or("");
        let top = text.contains("\\an8") || text.contains("\\an7") || text.contains("\\an9");
        cue(p, clean_ass(text), top)
    }
}

/// Keeps `<i>`; drops every other tag (`<font …>`, `<b>`, `{\an8}`) and fixes entities.
pub fn clean_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' => {
                let mut tag = String::new();
                for t in chars.by_ref() {
                    if t == '>' {
                        break;
                    }
                    tag.push(t);
                }
                let t = tag.trim().to_ascii_lowercase();
                if t == "i" || t == "/i" {
                    out.push('<');
                    out.push_str(&t);
                    out.push('>');
                }
            }
            '{' => {
                // SRT files often carry ASS overrides like {\an8}.
                for t in chars.by_ref() {
                    if t == '}' {
                        break;
                    }
                }
            }
            '\r' => {}
            _ => out.push(c),
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

/// ASS text: `{\i1}` / `{\i0}` become `<i>` / `</i>`, `\N` a new line, other overrides go,
/// and so do vector drawings (`{\p1}m 0 0 l 100 0 …{\p0}`: shapes, not words).
pub fn clean_ass(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut italic = false;
    let mut drawing = false;
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                let mut block = String::new();
                for t in chars.by_ref() {
                    if t == '}' {
                        break;
                    }
                    block.push(t);
                }
                for tag in block.split('\\') {
                    if tag == "i1" && !italic {
                        out.push_str("<i>");
                        italic = true;
                    } else if tag == "i0" && italic {
                        out.push_str("</i>");
                        italic = false;
                    } else if let Some(n) = tag.strip_prefix('p').and_then(|n| n.parse::<u8>().ok())
                    {
                        drawing = n > 0;
                    }
                }
            }
            _ if drawing => {}
            '\\' => match chars.peek() {
                Some('N') | Some('n') => {
                    chars.next();
                    out.push('\n');
                }
                Some('h') => {
                    chars.next();
                    out.push(' ');
                }
                _ => out.push('\\'),
            },
            _ => out.push(c),
        }
    }
    if italic {
        out.push_str("</i>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_ass_drawings() {
        assert_eq!(clean_ass("{\\p1}m 0 0 l 100 0 100 100{\\p0}Hello"), "Hello");
    }

    #[test]
    fn cleans_srt_markup() {
        assert_eq!(
            clean_html("{\\an8}<font color=\"#fff\"><i>Hello</i></font>\r\nthere &amp; back"),
            "<i>Hello</i>\nthere & back"
        );
    }

    #[test]
    fn cleans_ass() {
        assert_eq!(
            clean_ass("{\\pos(10,10)\\i1}Hi\\Nthere{\\i0}!"),
            "<i>Hi\nthere</i>!"
        );
        assert_eq!(clean_ass("plain"), "plain");
    }
}
