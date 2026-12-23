//! What the device can decode and pass through, as Kotlin lists it (`DeviceCaps.kt`).

use playback::decoding::{profile, DecoderConfig};

#[derive(Clone, Debug)]
pub struct DecoderInfo {
    pub mime: String,
    pub name: String,
    pub max_width: u32,
    pub max_height: u32,
    /// (profile, highest level) pairs, MediaCodecInfo.CodecProfileLevel constants.
    pub profiles: Vec<(i32, i32)>,
    /// True when hardware-accelerated (defaults to true when Kotlin didn't specify).
    pub hw: bool,
}

impl Default for DecoderInfo {
    fn default() -> Self {
        Self {
            mime: String::new(),
            name: String::new(),
            max_width: 0,
            max_height: 0,
            profiles: Vec::new(),
            hw: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Caps {
    pub decoders: Vec<DecoderInfo>,
    /// (AudioFormat encoding, most channels) the output takes compressed.
    pub passthrough: Vec<(i32, u16)>,
    pub vsync_ns: u64,
    /// The device's RAM in bytes, when Kotlin said.
    pub ram: Option<u64>,
    /// The most PCM channels the output plays now (0: Kotlin didn't say; 7.1 assumed).
    pub max_pcm: u16,
}

impl Caps {
    /// Lines from Kotlin, one per fact:
    /// `video|mime|name|maxW|maxH|p:l;p:l[|hw]`, `audio|mime|name|0|0|`, `pass|encoding|channels`,
    /// `vsync|ns`, `memory|bytes`, `pcm|channels`.
    pub fn parse(lines: &[String]) -> Caps {
        let mut c = Caps {
            vsync_ns: 16_683_333,
            ..Default::default()
        };
        let parse_decoder =
            |mime: &str, name: &str, w: &str, h: &str, profiles: &str, hw: bool| DecoderInfo {
                mime: mime.to_string(),
                name: name.to_string(),
                max_width: w.parse().unwrap_or(0),
                max_height: h.parse().unwrap_or(0),
                profiles: profiles
                    .split(';')
                    .filter_map(|pl| {
                        let (p, l) = pl.split_once(':')?;
                        Some((p.parse().ok()?, l.parse().ok()?))
                    })
                    .collect(),
                hw,
            };
        for l in lines {
            let f: Vec<&str> = l.split('|').collect();
            match f.as_slice() {
                ["video", mime, name, w, h, profiles] | ["audio", mime, name, w, h, profiles] => {
                    c.decoders
                        .push(parse_decoder(mime, name, w, h, profiles, true));
                }
                ["video", mime, name, w, h, profiles, hw]
                | ["audio", mime, name, w, h, profiles, hw] => {
                    c.decoders
                        .push(parse_decoder(mime, name, w, h, profiles, *hw != "0"));
                }
                ["pass", enc, ch] => {
                    if let (Ok(e), Ok(n)) = (enc.parse(), ch.parse()) {
                        c.passthrough.push((e, n));
                    }
                }
                ["vsync", ns] => c.vsync_ns = ns.parse().unwrap_or(16_683_333),
                ["memory", b] => c.ram = b.parse().ok(),
                ["pcm", ch] => c.max_pcm = ch.parse().unwrap_or(0),
                _ => {}
            }
        }
        c
    }

    /// Decoders that can take `cfg`, best first (the order Kotlin listed: hardware first).
    pub fn candidates<'a>(
        &'a self,
        cfg: &'a DecoderConfig,
    ) -> impl Iterator<Item = &'a DecoderInfo> + 'a {
        self.decoders
            .iter()
            .filter(move |d| d.mime == cfg.mime && fits(d, cfg))
    }
}

fn fits(d: &DecoderInfo, cfg: &DecoderConfig) -> bool {
    if let Some(v) = &cfg.video {
        // Width and height may be swapped (portrait video); compare the long and short sides.
        let (long, short) = (v.width.max(v.height), v.width.min(v.height));
        // Software decoders above 1080p drop frames and starve the CPU; refuse SW fallback for >1080p.
        if !d.hw && (long > 1920 || short > 1088) {
            return false;
        }
        let (dl, ds) = (d.max_width.max(d.max_height), d.max_width.min(d.max_height));
        if dl > 0 && (long > dl || short > ds) {
            return false;
        }
    }
    let Some(p) = cfg.profile else { return true };
    if d.profiles.is_empty() {
        return true;
    }
    let dolby = cfg.mime == "video/dolby-vision";
    d.profiles.iter().any(|(dp, _)| {
        *dp == p
            // HEVC Main 10 decoders play HDR10 even when they don't list the HDR10 profile.
            || (!dolby && p == profile::HEVC_MAIN10_HDR10 && *dp == profile::HEVC_MAIN10)
            // Every H.264 decoder plays 8-bit High, listed or not.
            || (cfg.mime == "video/avc" && p == 0x08)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::media::VideoParams;

    fn hevc(w: u32, h: u32, profile: Option<i32>, mime: &'static str) -> DecoderConfig {
        DecoderConfig {
            mime,
            csd: Vec::new(),
            profile,
            video: Some(VideoParams {
                width: w,
                height: h,
                ..Default::default()
            }),
            audio: None,
            max_input: 0,
            filters: Vec::new(),
            refs: None,
            label: String::new(),
        }
    }

    fn caps() -> Caps {
        let lines = [
            "video|video/hevc|c2.hw.hevc|3840|2160|1:183;2:183",
            "video|video/hevc|c2.sw.hevc|1920|1080|",
            "video|video/dolby-vision|c2.hw.dv|3840|2160|256:1",
            "audio|audio/eac3|c2.eac3|0|0|",
            "pass|18|8",
            "pass|x|8",
            "vsync|16666666",
            "memory|2147483648",
            "pcm|2",
            "nonsense",
        ];
        Caps::parse(&lines.map(String::from))
    }

    fn names(c: &Caps, cfg: &DecoderConfig) -> Vec<String> {
        c.candidates(cfg).map(|d| d.name.clone()).collect()
    }

    #[test]
    fn kotlins_lines_parse() {
        let c = caps();
        assert_eq!(c.decoders.len(), 4);
        assert_eq!(c.decoders[0].profiles, [(1, 183), (2, 183)]);
        assert_eq!(c.passthrough, [(18, 8)]);
        assert_eq!((c.vsync_ns, c.ram), (16_666_666, Some(2 << 30)));
        assert_eq!(Caps::parse(&[]).vsync_ns, 16_683_333);
        // The output's channels; an older app that doesn't say leaves 0 (7.1 assumed).
        assert_eq!(c.max_pcm, 2);
        assert_eq!(Caps::parse(&[]).max_pcm, 0);
    }

    #[test]
    fn a_picture_too_big_skips_the_decoder() {
        let c = caps();
        let uhd = hevc(3840, 2160, None, "video/hevc");
        assert_eq!(names(&c, &uhd), ["c2.hw.hevc"]);
        // Portrait: the long side is what counts.
        let tall = hevc(1080, 1920, None, "video/hevc");
        assert_eq!(names(&c, &tall), ["c2.hw.hevc", "c2.sw.hevc"]);
    }

    #[test]
    fn hdr10_plays_on_main_10_and_dolby_vision_needs_its_profile() {
        let c = caps();
        // HDR10 (0x1000) on a decoder listing only Main 10; the unlisted one takes anything.
        let hdr10 = hevc(1920, 1080, Some(0x1000), "video/hevc");
        assert_eq!(names(&c, &hdr10), ["c2.hw.hevc", "c2.sw.hevc"]);
        let p8 = hevc(3840, 2160, Some(256), "video/dolby-vision");
        assert_eq!(names(&c, &p8), ["c2.hw.dv"]);
        let p5 = hevc(3840, 2160, Some(32), "video/dolby-vision");
        assert!(names(&c, &p5).is_empty());
    }

    fn p7_track() -> shared::media::Track {
        use shared::media::{Codec, Dovi, Kind, Track};
        // hvcC: Main 10, 4-byte NAL lengths, no parameter set arrays.
        let mut hvcc = vec![1u8, 2];
        hvcc.resize(23, 0);
        hvcc[21] = 3;
        Track {
            id: 0,
            kind: Kind::Video,
            codec: Codec::Hevc,
            codec_id: "V_MPEGH/ISO/HEVC".into(),
            private: std::sync::Arc::from(hvcc),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: Some(VideoParams {
                width: 3840,
                height: 2160,
                dovi: Some(Dovi {
                    version_major: 1,
                    version_minor: 0,
                    profile: 7,
                    level: 6,
                    rpu: true,
                    el: true,
                    bl: true,
                    bl_compat_id: 6,
                }),
                ..Default::default()
            }),
            audio: None,
        }
    }

    fn first_fit(c: &Caps, t: &shared::media::Track) -> DecoderConfig {
        playback::decoding::options(t)
            .unwrap()
            .into_iter()
            .find(|o| c.candidates(o).next().is_some())
            .unwrap()
    }

    #[test]
    fn profile_7_plays_as_8_1_on_a_profile_8_tv() {
        use playback::decoding::FilterKind;
        use shared::codec::Transform;
        // The TV's DV decoder lists profile 8 only: 7 is converted here as it plays.
        let c = caps();
        let cfg = first_fit(&c, &p7_track());
        assert_eq!(cfg.profile, Some(0x100));
        assert_eq!(
            cfg.filters,
            [
                FilterKind::DoviP7ToP81 { length_size: 4 },
                FilterKind::AnnexB { length_size: 4 }
            ]
        );
        assert_eq!(cfg.label, "Dolby Vision 8.1 (from 7)");
        // Sent as 8.1 by the server: the same decoder, nothing to convert here.
        let mut t = p7_track();
        Transform::DoviP81.apply_to(&mut t);
        let cfg = first_fit(&c, &t);
        assert_eq!(cfg.profile, Some(0x100));
        assert_eq!(cfg.filters, [FilterKind::AnnexB { length_size: 4 }]);
        // A TV that takes profile 7 gets it as it is.
        let mut lines: Vec<String> =
            vec!["video|video/dolby-vision|c2.hw.dv7|3840|2160|128:1;256:1".into()];
        lines.push("video|video/hevc|c2.hw.hevc|3840|2160|2:183".into());
        let cfg = first_fit(&Caps::parse(&lines), &p7_track());
        assert_eq!(cfg.profile, Some(0x80));
        assert_eq!(cfg.filters, [FilterKind::AnnexB { length_size: 4 }]);
        // No Dolby Vision at all: the HDR10 base layer.
        let plain = Caps::parse(&["video|video/hevc|c2.hw.hevc|3840|2160|2:183".to_string()]);
        assert_eq!(first_fit(&plain, &p7_track()).mime, "video/hevc");
    }

    #[test]
    fn software_decoders_are_rejected_above_1080p_and_legacy_lines_default_hw() {
        let lines = [
            "video|video/hevc|c2.hw.hevc|3840|2160|1:183;2:183|1",
            "video|video/hevc|c2.android.hevc.decoder|3840|2160|1:183;2:183|0",
            "video|video/av01|c2.android.av1.decoder|3840|2160||0",
            "video|video/avc|c2.legacy.avc|3840|2160|",
        ];
        let c = Caps::parse(&lines.map(String::from));
        assert!(c.decoders[0].hw);
        assert!(!c.decoders[1].hw);
        assert!(!c.decoders[2].hw);
        assert!(c.decoders[3].hw);

        // 4K and 1440p skip the software HEVC decoder even though it claims 3840x2160.
        assert_eq!(
            names(&c, &hevc(3840, 2160, Some(2), "video/hevc")),
            ["c2.hw.hevc"]
        );
        assert_eq!(
            names(&c, &hevc(2560, 1440, Some(2), "video/hevc")),
            ["c2.hw.hevc"]
        );
        assert_eq!(
            names(&c, &hevc(2160, 3840, Some(2), "video/hevc")),
            ["c2.hw.hevc"]
        );
        // 4K AV1 with only a software decoder has no candidates (fails cleanly instead of limping).
        assert!(names(&c, &hevc(3840, 2160, None, "video/av01")).is_empty());

        // 1080p (landscape, 1088 macroblock height, and portrait) still permits software fallback.
        assert_eq!(
            names(&c, &hevc(1920, 1080, Some(2), "video/hevc")),
            ["c2.hw.hevc", "c2.android.hevc.decoder"]
        );
        assert_eq!(
            names(&c, &hevc(1920, 1088, Some(2), "video/hevc")),
            ["c2.hw.hevc", "c2.android.hevc.decoder"]
        );
        assert_eq!(
            names(&c, &hevc(1080, 1920, Some(2), "video/hevc")),
            ["c2.hw.hevc", "c2.android.hevc.decoder"]
        );
        assert_eq!(
            names(&c, &hevc(1920, 1080, None, "video/av01")),
            ["c2.android.av1.decoder"]
        );
        // Legacy 6-field line (no hw flag) remains accepted for 4K for backwards compatibility.
        assert_eq!(
            names(&c, &hevc(3840, 2160, None, "video/avc")),
            ["c2.legacy.avc"]
        );
    }
}
