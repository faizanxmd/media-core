//! A MediaFormat as plain data: what a decoder is configured with, built and checked without
//! Android (`mediacodec` turns it into a real AMediaFormat).

use coreplayer::codec::DecoderConfig;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(i32),
    Float(f32),
    Buf(Vec<u8>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec {
    pub entries: Vec<(String, Value)>,
}

impl Spec {
    pub fn str(&mut self, k: &str, v: &str) {
        self.entries.push((k.into(), Value::Str(v.into())));
    }
    pub fn int(&mut self, k: &str, v: i32) {
        self.entries.push((k.into(), Value::Int(v)));
    }
    pub fn float(&mut self, k: &str, v: f32) {
        self.entries.push((k.into(), Value::Float(v)));
    }
    pub fn buf(&mut self, k: &str, v: &[u8]) {
        self.entries.push((k.into(), Value::Buf(v.to_vec())));
    }
    #[cfg(test)]
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v)
    }
    #[cfg(test)]
    pub fn get_int(&self, k: &str) -> Option<i32> {
        match self.get(k) {
            Some(Value::Int(v)) => Some(*v),
            _ => None,
        }
    }

    /// The MediaFormat for a decoder config.
    pub fn for_config(cfg: &DecoderConfig) -> Spec {
        let mut f = Spec::default();
        f.str("mime", cfg.mime);
        for (i, csd) in cfg.csd.iter().enumerate() {
            f.buf(&format!("csd-{i}"), csd);
        }
        f.int("max-input-size", cfg.max_input as i32);
        // The profile picks the decoder (`device`); in the format only Dolby Vision needs it,
        // as with ExoPlayer: a strict decoder may refuse a profile it plays but doesn't list
        // (an HEVC Main 10 decoder given HDR10).
        if let Some(p) = cfg.profile.filter(|_| cfg.mime == "video/dolby-vision") {
            f.int("profile", p);
        }
        // No "level": ExoPlayer never sets one, and some vendor decoders read it more strictly
        // than the stream needs.
        // Real-time priority: the decoder must keep up with playback, not run as fast as it can.
        f.int("priority", 0);
        if let Some(v) = &cfg.video {
            f.int("width", v.width as i32);
            f.int("height", v.height as i32);
            // The largest picture to expect. Without it MediaTek's TV decoders report 0 x 0 and
            // fail to set up their display path.
            f.int("max-width", v.width.max(1920) as i32);
            f.int("max-height", v.height.max(1080) as i32);
            if let Some(fps) = v.fps {
                f.float("frame-rate", fps as f32);
                // Do not pin "operating-rate" to the nominal frame rate: Android TV vendor VPUs
                // drive DVFS from it, so 23.976 fps underclocks the decoder to minimum frequency
                // and leaves no headroom during 4K high-motion bitrate spikes.
            }
            if v.color.transfer != 0 {
                // From the primaries, as ExoPlayer does; the matrix when they're unset.
                // BT.601 comes in two: 625-line (PAL, BT.470BG) and 525-line (NTSC, SMPTE 170M).
                let standard = match (v.color.primaries, v.color.matrix) {
                    (1, _) | (0 | 2, 1) => 1,             // BT.709
                    (9, _) | (0 | 2, 9 | 10) => 6,        // BT.2020
                    (5, _) | (0 | 2, 5) => 2,             // BT.601 PAL
                    (4 | 6 | 7, _) | (0 | 2, 4 | 6) => 4, // BT.601 NTSC
                    _ => 0,
                };
                let transfer = match v.color.transfer {
                    16 => 6, // ST 2084 (PQ)
                    18 => 7, // HLG
                    1 | 6 | 14 | 15 => 3,
                    _ => 0,
                };
                if standard != 0 {
                    f.int("color-standard", standard);
                }
                if transfer != 0 {
                    f.int("color-transfer", transfer);
                }
                if v.color.range != 0 {
                    f.int("color-range", if v.color.range == 2 { 1 } else { 2 });
                }
            }
            if let Some(h) = &v.hdr {
                f.buf("hdr-static-info", &hdr_static_info(h));
            }
        }
        if let Some(a) = &cfg.audio {
            f.int("sample-rate", a.sample_rate as i32);
            f.int("channel-count", a.channels as i32);
        }
        f
    }
}

/// The 25-byte HDR static info blob MediaFormat takes (CTA-861.3 type 1, little-endian).
pub(crate) fn hdr_static_info(h: &coreplayer::media::HdrStatic) -> Vec<u8> {
    let mut v = vec![0u8];
    let chroma = |x: f32| ((x * 50_000.0).round() as u16).to_le_bytes();
    // Order: R, G, B primaries, white point.
    for (x, y) in h.primaries.iter().chain(std::iter::once(&h.white)) {
        v.extend_from_slice(&chroma(*x));
        v.extend_from_slice(&chroma(*y));
    }
    v.extend_from_slice(&(h.max_luminance.round() as u16).to_le_bytes());
    v.extend_from_slice(&((h.min_luminance * 10_000.0).round() as u16).to_le_bytes());
    v.extend_from_slice(&h.max_cll.to_le_bytes());
    v.extend_from_slice(&h.max_fall.to_le_bytes());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::media::{AudioParams, Color, HdrStatic, VideoParams};

    fn cfg(mime: &'static str, profile: Option<i32>, video: Option<VideoParams>) -> DecoderConfig {
        DecoderConfig {
            mime,
            csd: vec![vec![9], vec![8, 7]],
            profile,
            video,
            audio: None,
            max_input: 1000,
            filters: Vec::new(),
            refs: None,
            label: String::new(),
        }
    }

    #[test]
    fn the_profile_goes_in_only_for_dolby_vision() {
        let hevc = Spec::for_config(&cfg("video/hevc", Some(2), None));
        assert_eq!(hevc.get_int("profile"), None);
        let dv = Spec::for_config(&cfg("video/dolby-vision", Some(256), None));
        assert_eq!(dv.get_int("profile"), Some(256));
        assert_eq!(dv.get("csd-1"), Some(&Value::Buf(vec![8, 7])));
        assert_eq!(dv.get_int("max-input-size"), Some(1000));
        assert_eq!(dv.get_int("level"), None);
    }

    #[test]
    fn small_video_still_expects_a_full_hd_picture() {
        let v = VideoParams {
            width: 720,
            height: 576,
            fps: Some(25.0),
            ..Default::default()
        };
        let f = Spec::for_config(&cfg("video/avc", None, Some(v)));
        assert_eq!(f.get_int("width"), Some(720));
        assert_eq!(f.get_int("max-width"), Some(1920));
        assert_eq!(f.get_int("max-height"), Some(1080));
        assert_eq!(f.get("frame-rate"), Some(&Value::Float(25.0)));
        assert_eq!(f.get("operating-rate"), None);
        assert_eq!(f.get_int("color-transfer"), None);
    }

    #[test]
    fn hdr10_colour_and_mastering_data() {
        let v = VideoParams {
            width: 3840,
            height: 2160,
            color: Color {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                range: 1,
            },
            hdr: Some(HdrStatic {
                primaries: [(0.708, 0.292), (0.17, 0.797), (0.131, 0.046)],
                white: (0.3127, 0.329),
                max_luminance: 1000.0,
                min_luminance: 0.005,
                max_cll: 1000,
                max_fall: 400,
            }),
            ..Default::default()
        };
        let f = Spec::for_config(&cfg("video/hevc", None, Some(v)));
        // BT.2020, PQ, limited range.
        assert_eq!(f.get_int("color-standard"), Some(6));
        assert_eq!(f.get_int("color-transfer"), Some(6));
        assert_eq!(f.get_int("color-range"), Some(2));
        let Some(Value::Buf(b)) = f.get("hdr-static-info") else {
            panic!("no hdr-static-info")
        };
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        assert_eq!((b.len(), b[0]), (25, 0));
        assert_eq!((u16_at(1), u16_at(3)), (35_400, 14_600));
        assert_eq!((u16_at(13), u16_at(15)), (15_635, 16_450));
        assert_eq!((u16_at(17), u16_at(19)), (1000, 50));
        assert_eq!((u16_at(21), u16_at(23)), (1000, 400));
    }

    #[test]
    fn pal_and_ntsc_are_told_apart() {
        let sd = |primaries, matrix| {
            let v = VideoParams {
                width: 720,
                height: 576,
                color: Color {
                    primaries,
                    transfer: 6,
                    matrix,
                    range: 1,
                },
                ..Default::default()
            };
            Spec::for_config(&cfg("video/avc", None, Some(v))).get_int("color-standard")
        };
        assert_eq!(sd(5, 5), Some(2)); // a European DVD
        assert_eq!(sd(6, 6), Some(4)); // an American one
        assert_eq!(sd(2, 5), Some(2)); // primaries unset: from the matrix
        assert_eq!(sd(1, 1), Some(1));
    }

    #[test]
    fn audio_takes_rate_and_channels() {
        let mut c = cfg("audio/eac3", None, None);
        c.audio = Some(AudioParams {
            sample_rate: 48_000,
            channels: 6,
            bits: 0,
        });
        let f = Spec::for_config(&c);
        assert_eq!(f.get_int("sample-rate"), Some(48_000));
        assert_eq!(f.get_int("channel-count"), Some(6));
        assert_eq!(f.get_int("width"), None);
    }
}
