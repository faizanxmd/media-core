//! Subtitles, decoded here and drawn by the app.
//!
//! Text subtitles become `Text` cues with simple styling kept (italics) and everything else
//! stripped, so the app can draw them in its own type at its own size, always clear of the
//! controls. Picture subtitles (Blu-ray PGS) become RGBA bitmaps with their position on the
//! video frame, which the app scales with the picture.

pub mod file;
mod pgs;
mod text;

use crate::media::{Codec, Packet, Track};
use crate::time::Us;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: Us,
    /// `Us::MAX` until the next picture subtitle closes it.
    pub end: Us,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    /// Lines separated by '\n'. Italics are kept as `<i>…</i>`; nothing else is markup.
    Text {
        text: String,
        top: bool,
    },
    Bitmap(Arc<Bitmap>),
}

/// A subtitle picture placed on a canvas the size of the video it was made for.
#[derive(Debug, PartialEq)]
pub struct Bitmap {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub canvas_width: u32,
    pub canvas_height: u32,
    /// Pixels as ARGB u32s (Android Color ints, not premultiplied), row by row.
    pub argb: Vec<u32>,
}

pub enum Item {
    Cue(Cue),
    /// Picture subtitles: whatever shows ends here.
    Clear(Us),
}

pub trait Decoder: Send {
    fn decode(&mut self, p: &Packet) -> Vec<Item>;
}

/// A subtitle file beside the video ("Movie.en.srt"), offered as one more track.
#[derive(Clone, Debug)]
pub struct Sidecar {
    pub uri: String,
    pub codec: Codec,
    pub language: String,
    pub name: String,
    pub forced: bool,
    pub hearing_impaired: bool,
}

/// Sidecar tracks are numbered from here, clear of any file's own tracks.
pub const SIDECAR_BASE: crate::media::TrackId = 10_000;

impl Sidecar {
    /// The codec for a MIME type or file extension ("text/vtt", "srt").
    pub fn codec_for(s: &str) -> Option<Codec> {
        Some(match s.to_ascii_lowercase().as_str() {
            "application/x-subrip" | "text/x-subrip" | "srt" => Codec::Srt,
            "text/vtt" | "vtt" => Codec::WebVtt,
            "text/x-ssa" | "text/x-ass" | "ass" | "ssa" => Codec::Ass,
            _ => return None,
        })
    }

    pub fn track(&self, id: crate::media::TrackId) -> Track {
        Track {
            id,
            kind: crate::media::Kind::Subtitle,
            codec: self.codec.clone(),
            codec_id: "sidecar".into(),
            private: Arc::from(&[][..]),
            language: self.language.clone(),
            name: self.name.clone(),
            default: false,
            forced: self.forced,
            hearing_impaired: self.hearing_impaired,
            commentary: false,
            delay: Us::ZERO,
            video: None,
            audio: None,
        }
    }
}

pub fn supported(c: &Codec) -> bool {
    matches!(c, Codec::Srt | Codec::Ass | Codec::WebVtt | Codec::Pgs)
}

pub fn decoder(t: &Track) -> Option<Box<dyn Decoder>> {
    match t.codec {
        Codec::Srt | Codec::WebVtt => Some(Box::new(text::Plain)),
        Codec::Ass => Some(Box::new(text::Ass)),
        Codec::Pgs => Some(Box::new(pgs::Pgs::default())),
        _ => None,
    }
}
