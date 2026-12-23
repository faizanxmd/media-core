//! Sound: decode to PCM, or pass the compressed stream to the TV untouched.
//!
//! Passing through is best when the device can do it: the TV's own Dolby or DTS decoder does
//! the work, with its own processing (Atmos, dialogue enhancement) and no CPU cost here.

use super::{DecoderConfig, FilterKind};
use shared::codec::audio::aac_config;
use shared::error::{Error, Result};
use shared::media::{Codec, Track};
use shared::time::Us;

/// AudioFormat.ENCODING_* constants for compressed output.
pub mod encoding {
    pub const PCM_16: i32 = 2;
    pub const PCM_FLOAT: i32 = 4;
    pub const AC3: i32 = 5;
    pub const E_AC3: i32 = 6;
    pub const E_AC3_JOC: i32 = 18;
    pub const DTS: i32 = 7;
    pub const DTS_HD: i32 = 8;
    pub const DOLBY_TRUEHD: i32 = 14;
}

/// One way to play an audio track, best first.
#[derive(Clone, Debug)]
pub enum AudioOption {
    /// Hand the compressed frames to the audio output as `encoding`.
    Passthrough { encoding: i32, label: String },
    /// Decode with this config, output PCM.
    Decode(DecoderConfig),
}

impl AudioOption {
    pub fn label(&self) -> &str {
        match self {
            AudioOption::Passthrough { label, .. } => label,
            AudioOption::Decode(c) => &c.label,
        }
    }
}

pub fn audio_options(t: &Track) -> Result<Vec<AudioOption>> {
    let mut out = Vec::new();
    let pass = |encoding, what: &str| AudioOption::Passthrough {
        encoding,
        label: format!("{what} (to the TV)"),
    };
    match t.codec {
        Codec::Eac3 => out.push(pass(encoding::E_AC3, "DD+")),
        Codec::Ac3 => out.push(pass(encoding::AC3, "DD")),
        // Plain DTS goes as DTS: sent as DTS-HD, TVs open a 192 kHz high-bitrate link for it,
        // and some play it badly or not at all. A DTS-HD stream the file doesn't name as
        // one (MKV says A_DTS for both) is found in its first frame (`dts_exss`).
        Codec::Dts if dts_hd(t) => {
            out.push(pass(encoding::DTS_HD, "DTS-HD"));
            out.push(pass(encoding::DTS, "DTS"));
        }
        Codec::Dts => {
            out.push(pass(encoding::DTS, "DTS"));
            out.push(pass(encoding::DTS_HD, "DTS-HD"));
        }
        Codec::TrueHd => out.push(pass(encoding::DOLBY_TRUEHD, "TrueHD")),
        _ => {}
    }
    for c in options(t)? {
        out.push(AudioOption::Decode(c));
    }
    Ok(out)
}

/// Does the container say DTS track `t` is DTS-HD (lossless, high resolution or Express), or
/// has it more channels than the DTS core carries?
pub fn dts_hd(t: &Track) -> bool {
    matches!(
        t.codec_id.as_str(),
        "dtsh" | "dtsl" | "dtse" | "dtsx" | "A_DTS/LOSSLESS" | "A_DTS/EXPRESS"
    ) || t.audio.as_ref().is_some_and(|a| a.channels > 6)
}

/// TrueHD access units last 40 samples at 48 or 44.1 kHz (twice and four times as many at the
/// higher rates): the same time, 1/1200 s, across a family.
pub const TRUEHD_UNIT: Us = Us(833);

/// Decoder configs for `t` (PCM output).
pub fn options(t: &Track) -> Result<Vec<DecoderConfig>> {
    let a = t.audio.clone().unwrap_or_default();
    let cfg = |mime, csd: Vec<Vec<u8>>, label: &str| DecoderConfig {
        mime,
        csd,
        profile: None,
        video: None,
        audio: Some(a.clone()),
        // Room for a 7.1 24-bit FLAC or PCM frame; decoders only read it as a hint.
        max_input: 1 << 18,
        filters: Vec::new(),
        refs: None,
        label: format!("{label} {}", channels(a.channels)),
    };
    let private = t.private.to_vec();
    Ok(match &t.codec {
        Codec::Aac => {
            let csd = if private.is_empty() {
                let (rate, ch) = t
                    .audio
                    .as_ref()
                    .map_or((48_000, 2), |a| (a.sample_rate, a.channels));
                vec![aac_config(2, rate, rate, ch)]
            } else {
                vec![private]
            };
            vec![cfg("audio/mp4a-latm", csd, "AAC")]
        }
        Codec::Ac3 => vec![cfg("audio/ac3", vec![], "DD")],
        Codec::Eac3 => vec![
            // Decoded here, Atmos objects fold into the channels: it's DD+ either way.
            cfg("audio/eac3-joc", vec![], "DD+"),
            cfg("audio/eac3", vec![], "DD+"),
        ],
        Codec::Dts => vec![
            cfg("audio/vnd.dts.hd", vec![], "DTS-HD"),
            cfg("audio/vnd.dts", vec![], "DTS"),
        ],
        Codec::TrueHd => vec![cfg("audio/true-hd", vec![], "TrueHD")],
        Codec::Flac => vec![cfg("audio/flac", vec![private], "FLAC")],
        Codec::Opus => {
            // csd-1 and csd-2: pre-skip and seek pre-roll, in nanoseconds, little-endian.
            let pre_skip = if private.len() >= 12 {
                u16::from_le_bytes([private[10], private[11]]) as u64
            } else {
                0
            };
            let pre_skip_ns = pre_skip * 1_000_000_000 / 48_000;
            vec![cfg(
                "audio/opus",
                vec![
                    private,
                    pre_skip_ns.to_le_bytes().to_vec(),
                    80_000_000u64.to_le_bytes().to_vec(),
                ],
                "Opus",
            )]
        }
        Codec::Vorbis => vec![cfg("audio/vorbis", xiph_headers(&private)?, "Vorbis")],
        Codec::Mp3 => vec![cfg("audio/mpeg", vec![], "MP3")],
        &Codec::Pcm {
            bits,
            big_endian,
            float,
            signed,
        } => {
            let mut c = cfg("audio/raw", vec![], "PCM");
            if bits != 16 || big_endian || float {
                c.filters = vec![FilterKind::Pcm16 {
                    bits,
                    big_endian,
                    float,
                    signed,
                }];
            }
            vec![c]
        }
        c => return Err(Error::unsupported(format!("audio codec {}", c.label()))),
    })
}

fn channels(n: u16) -> String {
    match n {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n} ch"),
    }
}

/// Vorbis CodecPrivate: Xiph-laced identification, comment and setup headers.
/// MediaCodec wants identification as csd-0 and setup as csd-1.
fn xiph_headers(p: &[u8]) -> Result<Vec<Vec<u8>>> {
    let bad = || Error::malformed("bad Vorbis headers");
    if p.first() != Some(&2) {
        return Err(bad());
    }
    let mut i = 1;
    let mut sizes = [0usize; 2];
    for s in sizes.iter_mut() {
        loop {
            let b = *p.get(i).ok_or_else(bad)?;
            i += 1;
            *s += b as usize;
            if b != 255 {
                break;
            }
        }
    }
    let id = p.get(i..i + sizes[0]).ok_or_else(bad)?.to_vec();
    let setup_at = i + sizes[0] + sizes[1];
    let setup = p.get(setup_at..).ok_or_else(bad)?.to_vec();
    Ok(vec![id, setup])
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::codec::audio::dts_exss;

    fn dts_track(codec_id: &str, channels: u16) -> Track {
        Track {
            id: 0,
            kind: shared::media::Kind::Audio,
            codec: Codec::Dts,
            codec_id: codec_id.into(),
            private: std::sync::Arc::from(Vec::new()),
            language: String::new(),
            name: String::new(),
            default: false,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(shared::media::AudioParams {
                sample_rate: 48_000,
                channels,
                bits: 16,
            }),
        }
    }

    fn first_passthrough(t: &Track) -> i32 {
        match audio_options(t).unwrap().first() {
            Some(AudioOption::Passthrough { encoding, .. }) => *encoding,
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn plain_dts_goes_as_dts_and_dts_hd_as_dts_hd() {
        assert_eq!(first_passthrough(&dts_track("A_DTS", 6)), encoding::DTS);
        assert_eq!(first_passthrough(&dts_track("dtsc", 2)), encoding::DTS);
        assert_eq!(first_passthrough(&dts_track("dtsl", 6)), encoding::DTS_HD);
        assert_eq!(
            first_passthrough(&dts_track("A_DTS/LOSSLESS", 6)),
            encoding::DTS_HD
        );
        assert_eq!(first_passthrough(&dts_track("A_DTS", 8)), encoding::DTS_HD);
        // Either way the other one is still there to fall back on.
        assert_eq!(audio_options(&dts_track("A_DTS", 6)).unwrap().len(), 4);
        let core = [0x7F, 0xFE, 0x80, 0x01, 0, 0, 0, 0];
        assert!(!dts_exss(&core));
        let mut hd = core.to_vec();
        hd.extend_from_slice(&[0x64, 0x58, 0x20, 0x25, 0, 0]);
        assert!(dts_exss(&hd));
    }
}
