//! What picture and sound streams say about themselves, and how one is changed on its way.
//!
//! - [`nal`]: cutting H.264 and HEVC into units.
//! - [`headers`]: the colours and brightness a picture stream's own headers give.
//! - [`audio`]: the same for sound: frame lengths, Atmos, DTS-HD.
//! - [`dovi`]: Dolby Vision 7 rewritten as 8.1.
//! - [`bits`]: reading and writing single bits, which all of those need.
//!
//! A `core://` server can change a track on its side (`Transform`): Dolby Vision 7 to 8.1,
//! or sound the device can't play decoded to PCM. The player then sees the track as it will
//! arrive, and decodes it as such.

pub mod audio;
pub mod bits;
pub mod dovi;
pub mod headers;
pub mod nal;

use crate::media::{AudioParams, Codec, Kind, Track};

/// A change a `core://` server makes to a track as it sends it (`ClientMsg::Transform`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transform {
    /// Dolby Vision profile 7 sent as 8.1: no enhancement layer, RPUs rewritten.
    DoviP81,
    /// Sound decoded on the server and sent as 16-bit little-endian PCM (`pcm_params`).
    AudioPcm,
    /// `AudioPcm` mixed down to at most this many channels (`pcm_params_max`): for a device
    /// whose output takes no more, so the server sends a quarter of 7.1's bytes as stereo.
    AudioPcmMax(u16),
}

impl Transform {
    /// Wire value (`AudioPcmMax` is followed on the wire by its channel count).
    pub fn code(self) -> u8 {
        match self {
            Transform::DoviP81 => 1,
            Transform::AudioPcm => 2,
            Transform::AudioPcmMax(_) => 3,
        }
    }

    /// The transform of a wire value; `arg` is the byte after it, for the codes that take one.
    pub fn from_code(c: u8, arg: Option<u8>) -> Option<Transform> {
        match c {
            1 => Some(Transform::DoviP81),
            2 => Some(Transform::AudioPcm),
            3 => arg
                .filter(|&n| n > 0)
                .map(|n| Transform::AudioPcmMax(n as u16)),
            _ => None,
        }
    }

    /// The most channels decoded sound comes in, for the sound transforms.
    pub fn max_channels(self) -> Option<u16> {
        match self {
            Transform::DoviP81 => None,
            Transform::AudioPcm => Some(8),
            Transform::AudioPcmMax(n) => Some(n),
        }
    }

    /// Whether this can be done to `t`.
    pub fn applies(self, t: &Track) -> bool {
        match self {
            Transform::DoviP81 => {
                t.codec == Codec::Hevc
                    && t.video
                        .as_ref()
                        .and_then(|v| v.dovi)
                        .is_some_and(|d| d.profile == 7)
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                t.kind == Kind::Audio && audio::server_decodable(t)
            }
        }
    }

    /// `t` as it arrives once transformed.
    pub fn apply_to(self, t: &mut Track) {
        match self {
            Transform::DoviP81 => {
                if let Some(d) = t.video.as_mut().and_then(|v| v.dovi.as_mut()) {
                    d.profile = 8;
                    d.el = false;
                    d.bl_compat_id = 1;
                }
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                let max = self.max_channels().unwrap_or(8);
                let a = pcm_params_max(&t.audio.clone().unwrap_or_default(), max);
                t.codec = Codec::Pcm {
                    bits: 16,
                    big_endian: false,
                    float: false,
                    signed: true,
                };
                t.codec_id = "A_PCM/INT/LIT".into();
                t.private = std::sync::Arc::from(Vec::new());
                t.audio = Some(a);
            }
        }
    }
}

/// The PCM a server decodes a sound track to: its own rate up to 48 kHz (48 kHz above, or
/// when unknown), and mono, stereo, 5.1 or 7.1, the layouts every output takes in the same
/// channel order (FL FR FC LFE BL BR SL SR).
pub fn pcm_params(a: &AudioParams) -> AudioParams {
    pcm_params_max(a, 8)
}

/// `pcm_params` for an output that takes at most `max` channels: more are mixed down to the
/// largest of those layouts that fits (5.1 for six or seven, stereo for two to five; one
/// stays mono). Fewer are never mixed up.
pub fn pcm_params_max(a: &AudioParams, max: u16) -> AudioParams {
    let sample_rate = match a.sample_rate {
        0 => 48_000,
        r if r > 48_000 => 48_000,
        r => r,
    };
    let channels = match a.channels {
        0 | 2 => 2,
        1 => 1,
        3..=6 => 6,
        _ => 8,
    };
    let channels = match max {
        0 | 8.. => channels,
        6 | 7 => channels.min(6),
        _ => channels.min(2),
    };
    AudioParams {
        sample_rate,
        channels,
        bits: 16,
    }
}

/// Finds pictures nothing else refers to: they can be skipped on the way to a seek target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefCheck {
    H264,
    /// `layers`: the stream's temporal layers, from its hvcC (0 when it doesn't say).
    Hevc {
        layers: u8,
    },
}

impl RefCheck {
    /// True when this start-code access unit is a picture no other picture uses as a reference:
    /// decoding it only matters if it is shown.
    pub fn droppable(self, au: &[u8]) -> bool {
        nal::split_annexb(au)
            .into_iter()
            .find_map(|(s, e)| self.vcl(au, s, e))
            .unwrap_or(false)
    }

    /// `droppable` for a packet as the container holds it: NAL units with `length_size`-byte
    /// lengths (MP4, Matroska), or start codes (an Annex B stream in Matroska). The lengths are
    /// tried first and must cover the packet exactly; whatever reads as neither is kept.
    pub fn droppable_packet(self, au: &[u8], length_size: usize) -> bool {
        if let Some(nals) = nal::split_length_prefixed(au, length_size) {
            return nals
                .into_iter()
                .find_map(|(s, e)| self.vcl(au, s, e))
                .unwrap_or(false);
        }
        self.droppable(au)
    }

    /// For the NAL unit at `au[s..e]`: None when it is no picture slice, else whether the
    /// picture it starts is free to drop.
    fn vcl(self, au: &[u8], s: usize, e: usize) -> Option<bool> {
        if s >= e {
            return None;
        }
        let h = au[s];
        match self {
            RefCheck::H264 => {
                let kind = h & 0x1F;
                (kind == 1 || kind == 5).then_some(kind == 1 && (h >> 5) & 3 == 0)
            }
            RefCheck::Hevc { layers } => {
                let kind = nal::hevc_type(h);
                // VCL: even types below 16 are sub-layer non-reference pictures. Only within
                // their own layer: a higher layer's pictures may still use them, so only the
                // top layer's are free to skip.
                (kind <= 31).then(|| {
                    let tid = au.get(s + 1).map_or(0, |b| (b & 7).saturating_sub(1));
                    let top = layers.checked_sub(1).is_some_and(|top| tid == top);
                    kind < 16 && kind.is_multiple_of(2) && top
                })
            }
        }
    }

    /// How to tell the droppable pictures of track `t` as its container holds them: the check
    /// and the NAL length size. None when its pictures can't be told apart.
    pub fn for_track(t: &Track) -> Option<(RefCheck, usize)> {
        match t.codec {
            Codec::H264 => {
                let a = nal::parse_avcc(&t.private).ok()?;
                Some((RefCheck::H264, a.length_size))
            }
            Codec::Hevc => {
                let h = nal::parse_hvcc(&t.private).ok()?;
                Some((RefCheck::Hevc { layers: h.layers }, h.length_size))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_is_mixed_down_only_past_what_the_output_takes() {
        let a = |ch| AudioParams {
            sample_rate: 96_000,
            channels: ch,
            bits: 24,
        };
        let ch = |src, max| pcm_params_max(&a(src), max).channels;
        // No cap (or 8): the layouts as before.
        for (src, want) in [(1, 1), (2, 2), (6, 6), (8, 8), (5, 6), (7, 8)] {
            assert_eq!(ch(src, 8), want, "{src} ch");
            assert_eq!(ch(src, 0), want, "{src} ch, no cap");
            assert_eq!(pcm_params(&a(src)).channels, want);
        }
        // A stereo output: everything wider comes as stereo; mono stays mono.
        for (src, want) in [(1, 1), (2, 2), (6, 2), (8, 2)] {
            assert_eq!(ch(src, 2), want, "{src} ch to stereo");
        }
        // A 5.1 output: 7.1 to 5.1, nothing mixed up.
        for (src, want) in [(2, 2), (6, 6), (8, 6)] {
            assert_eq!(ch(src, 6), want, "{src} ch to 5.1");
        }
        // The rate is capped as ever.
        assert_eq!(pcm_params_max(&a(8), 2).sample_rate, 48_000);
        // And the track says so once changed.
        let mut t = Track {
            id: 1,
            kind: Kind::Audio,
            codec: Codec::TrueHd,
            codec_id: "A_TRUEHD".into(),
            private: std::sync::Arc::from(Vec::new()),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(a(8)),
        };
        assert!(Transform::AudioPcmMax(2).applies(&t));
        Transform::AudioPcmMax(2).apply_to(&mut t);
        assert_eq!(t.audio.unwrap().channels, 2);
        assert_eq!(
            Transform::from_code(3, Some(2)),
            Some(Transform::AudioPcmMax(2))
        );
        assert_eq!(Transform::from_code(3, None), None);
        assert_eq!(Transform::from_code(2, None), Some(Transform::AudioPcm));
    }

    #[test]
    fn finds_non_reference_pictures() {
        // HEVC TRAIL_N (type 0) is droppable, TRAIL_R (type 1) is not; a leading SEI is skipped.
        let au = |t: u8| vec![0, 0, 0, 1, 39 << 1, 1, 0xAA, 0, 0, 0, 1, t << 1, 1, 0xBB];
        let one = RefCheck::Hevc { layers: 1 };
        assert!(one.droppable(&au(0)));
        assert!(!one.droppable(&au(1)));
        // Two temporal layers: a TRAIL_N in layer 0 may be what layer 1 refers to.
        let in_layer = |t: u8, tid: u8| vec![0, 0, 0, 1, t << 1, tid + 1, 0xBB];
        let two = RefCheck::Hevc { layers: 2 };
        assert!(!two.droppable(&in_layer(0, 0)));
        assert!(two.droppable(&in_layer(0, 1)));
        // Not said: nothing is skipped.
        assert!(!RefCheck::Hevc { layers: 0 }.droppable(&au(0)));
        // H.264: non-IDR slice with nal_ref_idc 0 is droppable.
        assert!(RefCheck::H264.droppable(&[0, 0, 0, 1, 0x01, 0x88]));
        assert!(!RefCheck::H264.droppable(&[0, 0, 0, 1, 0x41, 0x88]));
    }

    #[test]
    fn finds_non_reference_pictures_in_container_packets() {
        // Length-prefixed (4 bytes): an SEI, then the slice.
        let lp = |t: u8| vec![0, 0, 0, 3, 39 << 1, 1, 0xAA, 0, 0, 0, 3, t << 1, 1, 0xBB];
        let one = RefCheck::Hevc { layers: 1 };
        assert!(one.droppable_packet(&lp(0), 4));
        assert!(!one.droppable_packet(&lp(1), 4));
        // H.264 with 2-byte lengths.
        assert!(RefCheck::H264.droppable_packet(&[0, 2, 0x01, 0x88], 2));
        assert!(!RefCheck::H264.droppable_packet(&[0, 2, 0x41, 0x88], 2));
        assert!(!RefCheck::H264.droppable_packet(&[0, 2, 0x65, 0x88], 2));
        // Start codes in a container (lengths that don't add up): read as Annex B.
        assert!(RefCheck::H264.droppable_packet(&[0, 0, 0, 1, 0x01, 0x88], 4));
        assert!(!RefCheck::H264.droppable_packet(&[0, 0, 0, 1, 0x41, 0x88], 4));
        // Garbage is kept.
        assert!(!RefCheck::H264.droppable_packet(&[9, 9, 9], 4));
    }
}
