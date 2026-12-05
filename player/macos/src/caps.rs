//! What this Mac plays itself. Everything else is changed on the server (`Transform`) or
//! refused.
//!
//! Pictures: H.264 (8-bit, 4:2:0), HEVC Main and Main 10 (HDR10 and HLG included) and Dolby
//! Vision 8.1, whose HEVC base layer VideoToolbox decodes (profile 7 arrives as 8.1). Sound:
//! 16-bit PCM only. Saying no to every compressed format is what makes the engine ask a
//! `core://` server to decode TrueHD, DTS-HD MA, AC-3 and E-AC-3 to PCM on its side.

use coreplayer::codec::DecoderConfig;

// MediaCodecInfo.CodecProfileLevel constants, as `codec::options` sets them.
const AVC_HIGH10: i32 = 0x10;
const AVC_HIGH422: i32 = 0x20;
const AVC_HIGH444: i32 = 0x40;
const HEVC_MAIN10: i32 = 0x02;
const HEVC_MAIN10_HDR10: i32 = 0x1000;
const DV_PROFILE_8: i32 = 0x100;

#[derive(Clone, Debug)]
pub struct Caps {
    pub h264: bool,
    pub hevc: bool,
    pub hevc_main10: bool,
    /// Dolby Vision 8.1, decoded as its HDR10 base layer.
    pub dolby_vision: bool,
    pub max_width: u32,
    pub max_height: u32,
    /// The most channels the sound output takes; 0 to ask the device when it opens.
    pub max_channels: u16,
    pub vsync_ns: u64,
}

impl Default for Caps {
    /// A Mac with VideoToolbox: every Mac macOS 15 runs on decodes HEVC Main 10 in hardware.
    fn default() -> Caps {
        Caps {
            h264: true,
            hevc: true,
            hevc_main10: true,
            dolby_vision: true,
            max_width: 8192,
            max_height: 4352,
            max_channels: 0,
            vsync_ns: 16_666_667,
        }
    }
}

impl Caps {
    /// Plays nothing but PCM: a machine without VideoToolbox (tests, and Linux builds).
    pub fn headless() -> Caps {
        Caps {
            h264: false,
            hevc: false,
            hevc_main10: false,
            dolby_vision: false,
            ..Caps::default()
        }
    }

    /// The display's refresh rate; 0 or nonsense keeps 60 Hz.
    pub fn with_refresh(mut self, hz: f64) -> Caps {
        if hz.is_finite() && (20.0..=500.0).contains(&hz) {
            self.vsync_ns = (1e9 / hz).round() as u64;
        }
        self
    }

    pub fn supports(&self, cfg: &DecoderConfig) -> bool {
        if cfg.mime == "audio/raw" {
            return cfg.audio.is_some();
        }
        if let Some(v) = &cfg.video {
            let (long, short) = (v.width.max(v.height), v.width.min(v.height));
            let (ml, ms) = (
                self.max_width.max(self.max_height),
                self.max_width.min(self.max_height),
            );
            if long > ml || short > ms {
                return false;
            }
        }
        match cfg.mime {
            "video/avc" => {
                self.h264 && !matches!(cfg.profile, Some(AVC_HIGH10 | AVC_HIGH422 | AVC_HIGH444))
            }
            "video/hevc" => match cfg.profile {
                Some(HEVC_MAIN10 | HEVC_MAIN10_HDR10) => self.hevc && self.hevc_main10,
                _ => self.hevc,
            },
            "video/dolby-vision" => self.dolby_vision && cfg.profile == Some(DV_PROFILE_8),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::codec::{self, FilterKind, Transform};
    use coreplayer::media::{AudioParams, Codec, Dovi, Kind, Track, VideoParams};
    use std::sync::Arc;

    fn track(kind: Kind, codec: Codec, private: Vec<u8>) -> Track {
        Track {
            id: 0,
            kind,
            codec,
            codec_id: String::new(),
            private: Arc::from(private),
            language: "en".into(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: None,
        }
    }

    /// hvcC with Main 10 and 4-byte NAL lengths, no parameter set arrays.
    fn hvcc() -> Vec<u8> {
        let mut h = vec![1u8, 2];
        h.resize(23, 0);
        h[21] = 3;
        h
    }

    fn hevc(w: u32, h: u32, dovi: Option<Dovi>) -> Track {
        let mut t = track(Kind::Video, Codec::Hevc, hvcc());
        t.video = Some(VideoParams {
            width: w,
            height: h,
            dovi,
            ..Default::default()
        });
        t
    }

    fn dovi(profile: u8) -> Dovi {
        Dovi {
            version_major: 1,
            version_minor: 0,
            profile,
            level: 6,
            rpu: true,
            el: profile == 7,
            bl: true,
            bl_compat_id: if profile == 7 { 6 } else { 1 },
        }
    }

    fn first_fit(c: &Caps, t: &Track) -> Option<codec::DecoderConfig> {
        codec::options(t)
            .unwrap()
            .into_iter()
            .find(|o| c.supports(o))
    }

    #[test]
    fn hevc_main_10_and_8k_play_and_bigger_does_not() {
        let c = Caps::default();
        assert!(first_fit(&c, &hevc(3840, 2160, None)).is_some());
        assert!(first_fit(&c, &hevc(7680, 4320, None)).is_some());
        assert!(first_fit(&c, &hevc(16384, 8640, None)).is_none());
        let no10 = Caps {
            hevc_main10: false,
            ..Caps::default()
        };
        assert!(first_fit(&no10, &hevc(1920, 1080, None)).is_none());
    }

    #[test]
    fn dolby_vision_8_plays_and_7_becomes_8_1() {
        let c = Caps::default();
        let p8 = first_fit(&c, &hevc(3840, 2160, Some(dovi(8)))).unwrap();
        assert_eq!(p8.mime, "video/dolby-vision");
        // Profile 7: converted on its way in (or by the server, `adapt`).
        let p7 = first_fit(&c, &hevc(3840, 2160, Some(dovi(7)))).unwrap();
        assert_eq!(p7.profile, Some(DV_PROFILE_8));
        assert!(p7
            .filters
            .iter()
            .any(|f| matches!(f, FilterKind::DoviP7ToP81 { .. })));
        let mut sent = hevc(3840, 2160, Some(dovi(7)));
        Transform::DoviP81.apply_to(&mut sent);
        let p81 = first_fit(&c, &sent).unwrap();
        assert_eq!(p81.filters, [FilterKind::AnnexB { length_size: 4 }]);
        // Profile 5 has no base layer to fall back on.
        assert!(first_fit(&c, &hevc(3840, 2160, Some(dovi(5)))).is_none());
    }

    #[test]
    fn compressed_sound_is_left_to_the_server() {
        let c = Caps::default();
        let mut thd = track(Kind::Audio, Codec::TrueHd, Vec::new());
        thd.audio = Some(AudioParams {
            sample_rate: 48_000,
            channels: 8,
            bits: 24,
        });
        assert!(first_fit(&c, &thd).is_none());
        assert!(Transform::AudioPcm.applies(&thd));
        Transform::AudioPcm.apply_to(&mut thd);
        let pcm = first_fit(&c, &thd).unwrap();
        assert_eq!(pcm.mime, "audio/raw");
    }

    #[test]
    fn headless_plays_only_pcm() {
        let c = Caps::headless();
        assert!(first_fit(&c, &hevc(1920, 1080, None)).is_none());
    }

    #[test]
    fn refresh_rates() {
        assert_eq!(Caps::default().with_refresh(120.0).vsync_ns, 8_333_333);
        assert_eq!(Caps::default().with_refresh(0.0).vsync_ns, 16_666_667);
        assert_eq!(Caps::default().with_refresh(f64::NAN).vsync_ns, 16_666_667);
    }
}
