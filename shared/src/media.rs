//! What a file contains, independent of its container: tracks, their codecs, and packets.
//! Every demuxer produces these and every later stage consumes only these.

use crate::time::Us;
use std::sync::Arc;

/// A track's number inside one opened file. Assigned by the demuxer, dense from 0.
pub type TrackId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
}

/// The codecs the player knows by name. Anything else keeps its container id in `Other`
/// so it can still be listed, logged and rejected precisely.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    // video
    H264,
    Hevc,
    Av1,
    Vp9,
    Mpeg2,
    // audio
    Aac,
    Ac3,
    Eac3,
    TrueHd,
    Dts,
    Flac,
    Opus,
    Vorbis,
    Mp3,
    /// Integer PCM, little-endian unless `big_endian`.
    Pcm {
        bits: u8,
        big_endian: bool,
        float: bool,
        /// 8-bit samples are signed (MP4 and MOV), not unsigned (WAV, Matroska). Wider
        /// integer samples are always signed.
        signed: bool,
    },
    // subtitles
    Srt,
    Ass,
    WebVtt,
    Pgs,
    VobSub,
    Other(String),
}

impl Codec {
    pub fn kind(&self) -> Option<Kind> {
        use Codec::*;
        Some(match self {
            H264 | Hevc | Av1 | Vp9 | Mpeg2 => Kind::Video,
            Aac | Ac3 | Eac3 | TrueHd | Dts | Flac | Opus | Vorbis | Mp3 | Pcm { .. } => {
                Kind::Audio
            }
            Srt | Ass | WebVtt | Pgs | VobSub => Kind::Subtitle,
            Other(_) => return None,
        })
    }

    /// The MIME type apps (and Media3) use for this codec.
    pub fn mime(&self) -> &'static str {
        use Codec::*;
        match self {
            H264 => "video/avc",
            Hevc => "video/hevc",
            Av1 => "video/av01",
            Vp9 => "video/x-vnd.on2.vp9",
            Mpeg2 => "video/mpeg2",
            Aac => "audio/mp4a-latm",
            Ac3 => "audio/ac3",
            Eac3 => "audio/eac3",
            TrueHd => "audio/true-hd",
            Dts => "audio/vnd.dts",
            Flac => "audio/flac",
            Opus => "audio/opus",
            Vorbis => "audio/vorbis",
            Mp3 => "audio/mpeg",
            Pcm { .. } => "audio/raw",
            Srt => "application/x-subrip",
            Ass => "text/x-ssa",
            WebVtt => "text/vtt",
            Pgs => "application/pgs",
            VobSub => "application/vobsub",
            Other(_) => "application/octet-stream",
        }
    }

    /// The short name people see in stats ("HEVC", "DD+").
    pub fn label(&self) -> String {
        use Codec::*;
        match self {
            H264 => "H.264".into(),
            Hevc => "HEVC".into(),
            Av1 => "AV1".into(),
            Vp9 => "VP9".into(),
            Mpeg2 => "MPEG-2".into(),
            Aac => "AAC".into(),
            Ac3 => "DD".into(),
            Eac3 => "DD+".into(),
            TrueHd => "TrueHD".into(),
            Dts => "DTS".into(),
            Flac => "FLAC".into(),
            Opus => "Opus".into(),
            Vorbis => "Vorbis".into(),
            Mp3 => "MP3".into(),
            Pcm { bits, .. } => format!("PCM {bits}-bit"),
            Srt => "SRT".into(),
            Ass => "ASS".into(),
            WebVtt => "WebVTT".into(),
            Pgs => "PGS".into(),
            VobSub => "VobSub".into(),
            Other(s) => s.clone(),
        }
    }
}

/// Colour description of a video track (ITU-T H.273 code points, as containers store them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Color {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    /// 1 = limited (TV), 2 = full. 0 = unknown.
    pub range: u8,
}

impl Color {
    pub const TRANSFER_PQ: u8 = 16;
    pub const TRANSFER_HLG: u8 = 18;
    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer, Self::TRANSFER_PQ | Self::TRANSFER_HLG)
    }
}

/// HDR10 static metadata: the mastering display and the content's light levels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HdrStatic {
    /// Chromaticity x,y for R, G, B and white point, in 0..1.
    pub primaries: [(f32, f32); 3],
    pub white: (f32, f32),
    /// Mastering luminance in cd/m².
    pub max_luminance: f32,
    pub min_luminance: f32,
    /// MaxCLL and MaxFALL in cd/m², 0 when unknown.
    pub max_cll: u16,
    pub max_fall: u16,
}

/// Dolby Vision configuration record (dvcC / dvvC), the same in MKV and MP4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dovi {
    pub version_major: u8,
    pub version_minor: u8,
    pub profile: u8,
    pub level: u8,
    pub rpu: bool,
    pub el: bool,
    pub bl: bool,
    /// 1 = HDR10-compatible base layer (profile 8.1), 2 = SDR (8.2), 4 = HLG (8.4), 0 = none.
    pub bl_compat_id: u8,
}

impl Dovi {
    /// Parses the 24-byte DOVIDecoderConfigurationRecord.
    pub fn parse(b: &[u8]) -> Option<Dovi> {
        if b.len() < 5 {
            return None;
        }
        Some(Dovi {
            version_major: b[0],
            version_minor: b[1],
            profile: b[2] >> 1,
            level: ((b[2] & 1) << 5) | (b[3] >> 3),
            rpu: b[3] & 0x04 != 0,
            el: b[3] & 0x02 != 0,
            bl: b[3] & 0x01 != 0,
            bl_compat_id: b[4] >> 4,
        })
    }
    /// "8.1", "7.6", "5".
    pub fn label(&self) -> String {
        match self.profile {
            8 => format!("8.{}", self.bl_compat_id),
            7 => "7".into(),
            p => p.to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    /// The size the whole coded frame is shown at, when its pixels aren't square. It says
    /// nothing about black bars inside the frame.
    pub display: Option<(u32, u32)>,
    /// Frames per second, when known.
    pub fps: Option<f64>,
    pub color: Color,
    pub hdr: Option<HdrStatic>,
    pub dovi: Option<Dovi>,
}

/// Pixel shapes that exist; anything else in a file is a mistake.
pub const PIXEL_ASPECTS: std::ops::RangeInclusive<f64> = 0.25..=4.0;

impl VideoParams {
    /// How much wider than high a pixel is shown (1 for square ones, and when the file makes
    /// no sense).
    pub fn pixel_aspect(&self) -> f64 {
        let Some((dw, dh)) = self.display else {
            return 1.0;
        };
        let pixel = dw as f64 * self.height as f64 / (dh as f64 * self.width as f64);
        if PIXEL_ASPECTS.contains(&pixel) {
            pixel
        } else {
            1.0
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioParams {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub id: TrackId,
    pub kind: Kind,
    pub codec: Codec,
    /// The container's own codec string ("V_MPEGH/ISO/HEVC"), kept for logs.
    pub codec_id: String,
    /// Codec setup bytes: avcC, hvcC, AudioSpecificConfig, ASS header, …
    pub private: Arc<[u8]>,
    /// BCP-47-ish language ("en", "hi"), or empty when the file says nothing.
    pub language: String,
    pub name: String,
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub commentary: bool,
    pub video: Option<VideoParams>,
    pub audio: Option<AudioParams>,
}

impl Track {
    /// Many files say what a track is for only in its name ("English SDH", "Forced").
    pub fn read_name(&mut self) {
        let name = self.name.to_lowercase();
        self.forced |= name.contains("forced");
        self.hearing_impaired |= name.contains("sdh") || name.contains("hearing");
        self.commentary |= name.contains("comment");
    }
}

/// Everything known about an opened file before any packet is read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    /// "matroska", "mp4".
    pub container: &'static str,
    pub duration: Option<Us>,
    pub tracks: Vec<Track>,
    pub chapters: Vec<Chapter>,
    pub title: Option<String>,
    /// The file can jump to a time without reading it through (it has an index).
    pub seekable: bool,
}

impl MediaInfo {
    pub fn track(&self, id: TrackId) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }
    pub fn of_kind(&self, k: Kind) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(move |t| t.kind == k)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    pub start: Us,
    pub title: String,
}

/// One compressed frame (or audio access unit) as the container stored it.
#[derive(Clone, PartialEq)]
pub struct Packet {
    pub track: TrackId,
    pub pts: Us,
    /// Decode time, when the container gives one (MP4). MKV only stores presentation times.
    pub dts: Option<Us>,
    pub duration: Option<Us>,
    /// Starts a group the decoder can begin from.
    pub key: bool,
    pub data: Vec<u8>,
    /// Byte offset of the packet's container block, for diagnostics and the index.
    pub pos: u64,
}

impl std::fmt::Debug for Packet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Packet(t{} {} {}{} B @{})",
            self.track,
            self.pts,
            if self.key { "K " } else { "" },
            self.data.len(),
            self.pos
        )
    }
}

/// Containers store ISO 639-2 ("eng", "hin", "und") or BCP 47 ("en-US"); apps want the primary
/// language in two letters where one exists, and nothing for "und".
pub fn normalise_language(l: &str) -> String {
    let l = l.trim().to_ascii_lowercase();
    // BCP 47 ("en-US"): the primary language is what the app matches on.
    let l = l.split('-').next().unwrap_or("").to_string();
    let two = match l.as_str() {
        "eng" => "en",
        "hin" => "hi",
        "spa" => "es",
        "fre" | "fra" => "fr",
        "ger" | "deu" => "de",
        "ita" => "it",
        "jpn" => "ja",
        "kor" => "ko",
        "chi" | "zho" => "zh",
        "por" => "pt",
        "rus" => "ru",
        "ara" => "ar",
        "tam" => "ta",
        "tel" => "te",
        "mal" => "ml",
        "kan" => "kn",
        "ben" => "bn",
        "mar" => "mr",
        "urd" => "ur",
        "tur" => "tr",
        "pol" => "pl",
        "dut" | "nld" => "nl",
        "swe" => "sv",
        "dan" => "da",
        "nor" => "no",
        "fin" => "fi",
        "tha" => "th",
        "ind" => "id",
        "vie" => "vi",
        "heb" => "he",
        "gre" | "ell" => "el",
        "und" | "" => "",
        other => return other.to_string(),
    };
    two.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dovi_record_profile_8_1() {
        // version 1.0, profile 8, level 6, rpu+bl, compat 1 (as written by mkvmerge/dovi_tool).
        let b = [1, 0, 0x10, 0x35, 0x10, 0, 0, 0];
        let d = Dovi::parse(&b).unwrap();
        assert_eq!(
            (d.profile, d.level, d.rpu, d.el, d.bl, d.bl_compat_id),
            (8, 6, true, false, true, 1)
        );
        assert_eq!(d.label(), "8.1");
    }
}
