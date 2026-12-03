//! Audio tracks: decode to PCM, or pass the compressed stream to the TV untouched.
//!
//! Passing through is best when the device can do it: the TV's own Dolby or DTS decoder does
//! the work, with its own processing (Atmos, dialogue enhancement) and no CPU cost here.

use super::DecoderConfig;
use crate::error::{Error, Result};
use crate::media::{Codec, Track};
use crate::time::Us;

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

/// Does this DTS frame carry a DTS-HD extension substream (sync word 0x64582025), after its
/// core or on its own?
pub fn dts_exss(f: &[u8]) -> bool {
    f.windows(4).any(|w| w == [0x64, 0x58, 0x20, 0x25])
}

/// TrueHD access units last 40 samples at 48 or 44.1 kHz (twice and four times as many at the
/// higher rates): the same time, 1/1200 s, across a family.
pub const TRUEHD_UNIT: Us = Us(833);

/// The Matroska codec id a server decoding `t` to PCM (`Transform::AudioPcm`) hands its
/// decoder, with the codec private data it goes with. None for sound it can't decode.
pub fn matroska_codec(t: &Track) -> Option<(&'static str, Vec<u8>)> {
    let from_mkv = t.codec_id.starts_with("A_");
    let private = t.private.to_vec();
    Some(match &t.codec {
        Codec::TrueHd => ("A_TRUEHD", Vec::new()),
        Codec::Dts => ("A_DTS", Vec::new()),
        Codec::Ac3 => ("A_AC3", Vec::new()),
        Codec::Eac3 => ("A_EAC3", Vec::new()),
        Codec::Mp3 => ("A_MPEG/L3", Vec::new()),
        Codec::Aac => {
            let csd = if private.is_empty() {
                let a = t.audio.clone().unwrap_or_default();
                aac_config(
                    2,
                    a.sample_rate.max(8000),
                    a.sample_rate.max(8000),
                    a.channels.max(1),
                )
            } else {
                private
            };
            ("A_AAC", csd)
        }
        // Their private data is laid out differently in MP4: only Matroska's is taken.
        Codec::Flac if from_mkv => ("A_FLAC", private),
        Codec::Opus if from_mkv => ("A_OPUS", private),
        Codec::Vorbis if from_mkv => ("A_VORBIS", private),
        _ => return None,
    })
}

/// Whether a server can decode `t` to PCM for the player.
pub fn server_decodable(t: &Track) -> bool {
    matroska_codec(t).is_some()
}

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
                c.filters = vec![super::FilterKind::Pcm16 {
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

/// The "decoder" for 16-bit little-endian PCM (`audio/raw`, after any `Pcm16` filter): the
/// packets already are what the output takes, so they go straight through with their own
/// times. No hardware decoder is used up, and nothing is lost or delayed.
pub struct RawPcm {
    format: crate::platform::AudioFormat,
    queue: std::collections::VecDeque<crate::platform::Pcm>,
}

impl RawPcm {
    /// Packets held before `queue` says "full", as a hardware decoder's input slots do.
    const SLOTS: usize = 8;

    pub fn new(cfg: &DecoderConfig) -> RawPcm {
        let a = cfg.audio.clone().unwrap_or_default();
        RawPcm {
            format: crate::platform::AudioFormat {
                encoding: encoding::PCM_16,
                sample_rate: a.sample_rate.max(1),
                channels: a.channels.max(1),
            },
            queue: std::collections::VecDeque::new(),
        }
    }
}

impl crate::platform::AudioDecoder for RawPcm {
    fn name(&self) -> String {
        "core.pcm".into()
    }
    fn queue(&mut self, data: &[u8], pts: Us) -> Result<bool> {
        if self.queue.len() >= Self::SLOTS {
            return Ok(false);
        }
        // Whole frames only: a torn one would swap the channels of everything after it.
        let fb = self.format.frame_bytes();
        let whole = data.len() - data.len() % fb.max(1);
        if whole > 0 {
            self.queue.push_back(crate::platform::Pcm {
                pts,
                data: data[..whole].to_vec(),
            });
        }
        Ok(true)
    }
    fn dequeue(&mut self, _wait: std::time::Duration) -> Result<Option<crate::platform::Pcm>> {
        Ok(self.queue.pop_front())
    }
    fn format(&self) -> Option<crate::platform::AudioFormat> {
        Some(self.format)
    }
    fn flush(&mut self) -> Result<()> {
        self.queue.clear();
        Ok(())
    }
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

/// An AudioSpecificConfig, for files that leave it out: audio object `object` (2 is LC) at
/// `rate`, `channels` of it. An `out_rate` other than `rate` is HE-AAC: SBR doubles the
/// core's rate, said outright so no decoder takes the core rate for the real one.
pub fn aac_config(object: u8, rate: u32, out_rate: u32, channels: u16) -> Vec<u8> {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let idx = |r: u32| RATES.iter().position(|x| *x == r).unwrap_or(3) as u32;
    let ch = (channels as u32).min(15);
    // (bits, value), most significant first.
    let mut fields = vec![];
    if out_rate != rate && out_rate > 0 {
        fields.extend([
            (5, 5),
            (4, idx(rate)),
            (4, ch),
            (4, idx(out_rate)),
            (5, object as u32),
        ]);
    } else {
        fields.extend([(5, object as u32), (4, idx(rate)), (4, ch)]);
    }
    // GASpecificConfig: 1024-sample frames, no core coder, no extension.
    fields.push((3, 0));
    let mut out = Vec::new();
    let (mut acc, mut n) = (0u32, 0u32);
    for (bits, v) in fields {
        acc = (acc << bits) | (v & ((1 << bits) - 1));
        n += bits;
        while n >= 8 {
            out.push((acc >> (n - 8)) as u8);
            n -= 8;
        }
    }
    if n > 0 {
        out.push((acc << (8 - n)) as u8);
    }
    out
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

/// How long one compressed frame plays, read from its header (AC-3, E-AC-3, DTS). Passthrough
/// needs it when the container gives no duration: the default would be 3x off for DTS.
pub fn frame_duration(f: &[u8]) -> Option<Us> {
    let (samples, rate): (u32, u32) = match f {
        [_, _, _, _, 0xF8, 0x72, 0x6F, 0xBA, b8, ..] => {
            // TrueHD major sync: the sampling rate code, then 40 samples per 48/44.1 kHz.
            let code = b8 >> 4;
            let base = match code & 7 {
                0 => 40,
                1 => 80,
                2 => 160,
                _ => return None,
            };
            let rate = (if code & 8 == 0 { 48_000 } else { 44_100 }) * (base / 40);
            (base, rate)
        }
        [0x0B, 0x77, _, _, b4, b5, ..] if b5 >> 3 <= 10 => {
            // AC-3: always 6 blocks of 256.
            let rate = [48_000, 44_100, 32_000].get((b4 >> 6) as usize)?;
            (1536, *rate)
        }
        [0x0B, 0x77, _, _, b4, b5, ..] if (11..=16).contains(&(b5 >> 3)) => {
            // E-AC-3: fscod, then either a reduced rate (6 blocks) or a block count.
            let fscod = b4 >> 6;
            if fscod == 3 {
                let rate = [24_000, 22_050, 16_000].get(((b4 >> 4) & 3) as usize)?;
                (1536, *rate)
            } else {
                let blocks = [1, 2, 3, 6][((b4 >> 4) & 3) as usize];
                (blocks * 256, [48_000, 44_100, 32_000][fscod as usize])
            }
        }
        [0x7F, 0xFE, 0x80, 0x01, b4, b5, _, _, b8, ..] => {
            // DTS core: NBLKS (7 bits) blocks of 32 samples; SFREQ after FSIZE and AMODE.
            let blocks = (((*b4 as u32) & 1) << 6 | (*b5 as u32) >> 2) + 1;
            const RATES: [u32; 16] = [
                0, 8000, 16000, 32000, 0, 0, 11025, 22050, 44100, 0, 0, 12000, 24000, 48000, 0, 0,
            ];
            let rate = RATES[((b8 >> 2) & 15) as usize];
            (blocks * 32, rate)
        }
        _ => return None,
    };
    (rate > 0).then(|| Us(samples as i64 * 1_000_000 / rate as i64))
}

/// Whether an E-AC-3 frame carries Dolby Atmos (JOC), from the extension flag at the end of its
/// bitstream info (as ExoPlayer reads it). Atmos goes to the TV as its own encoding.
pub fn eac3_atmos(f: &[u8]) -> bool {
    eac3_addbsi(f).is_some_and(|a| a == [1])
}

/// The additional bitstream info of an E-AC-3 frame: the fields before it are skipped exactly.
fn eac3_addbsi(f: &[u8]) -> Option<Vec<u8>> {
    let mut b = Bits {
        d: f.get(2..)?,
        at: 0,
    };
    if f.get(..2)? != [0x0B, 0x77] {
        return None;
    }
    let strmtyp = b.get(2)?;
    b.skip(3 + 11)?; // substreamid, frmsiz
    let fscod = b.get(2)?;
    let numblkscod = if fscod == 3 {
        b.skip(2)?;
        3
    } else {
        b.get(2)?
    };
    let blocks = [1, 2, 3, 6][numblkscod as usize];
    let acmod = b.get(3)?;
    let lfeon = b.get(1)? == 1;
    if b.get(5)? != 16 {
        return None; // bsid: not E-AC-3
    }
    b.skip(5)?; // dialnorm
    b.opt(8)?; // compr
    if acmod == 0 {
        b.skip(5)?;
        b.opt(8)?;
    }
    if strmtyp == 1 {
        b.opt(16)?; // chanmap
    }
    if b.get(1)? == 1 {
        // mixmdate
        if acmod > 2 {
            b.skip(2)?;
        }
        if acmod & 1 == 1 && acmod > 2 {
            b.skip(6)?;
        }
        if acmod & 4 != 0 {
            b.skip(6)?;
        }
        if lfeon {
            b.opt(5)?;
        }
        if strmtyp == 0 {
            b.opt(6)?; // pgmscl
            if acmod == 0 {
                b.opt(6)?;
            }
            b.opt(6)?; // extpgmscl
            match b.get(2)? {
                1 => b.skip(5)?,
                2 => b.skip(12)?,
                3 => {
                    let len = b.get(5)? as usize;
                    b.skip((len + 2) * 8)?;
                }
                _ => {}
            }
            if acmod < 2 {
                b.opt(14)?;
                if acmod == 0 {
                    b.opt(14)?;
                }
            }
            if b.get(1)? == 1 {
                // frmmixcfginfoe
                if numblkscod == 0 {
                    b.skip(5)?;
                } else {
                    for _ in 0..blocks {
                        b.opt(5)?;
                    }
                }
            }
        }
    }
    if b.get(1)? == 1 {
        // infomdate
        b.skip(5)?;
        if acmod == 2 {
            b.skip(4)?;
        }
        if acmod >= 6 {
            b.skip(2)?;
        }
        b.opt(8)?; // audprodi
        if acmod == 0 {
            b.opt(8)?;
        }
        if fscod < 3 {
            b.skip(1)?;
        }
    }
    if strmtyp == 0 && numblkscod != 3 {
        b.skip(1)?; // convsync
    }
    if strmtyp == 2 && (numblkscod == 3 || b.get(1)? == 1) {
        b.skip(6)?; // frmsizecod
    }
    if b.get(1)? == 0 {
        return Some(Vec::new());
    }
    let len = b.get(6)? as usize + 1;
    (0..len).map(|_| b.get(8).map(|x| x as u8)).collect()
}

/// A big-endian bit reader over a frame header.
struct Bits<'a> {
    d: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn get(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.d.get(self.at / 8)?;
            v = (v << 1) | ((byte >> (7 - self.at % 8)) & 1) as u32;
            self.at += 1;
        }
        Some(v)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.at += n;
        (self.at <= self.d.len() * 8).then_some(())
    }
    /// A flag, then `n` bits if it is set.
    fn opt(&mut self, n: usize) -> Option<()> {
        if self.get(1)? == 1 {
            self.skip(n)?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_lc_stereo_48k() {
        let a = crate::media::AudioParams {
            sample_rate: 48000,
            channels: 2,
            bits: 0,
        };
        assert_eq!(
            aac_config(2, a.sample_rate, a.sample_rate, a.channels),
            vec![0x11, 0x90]
        );
    }

    #[test]
    fn he_aac_says_both_rates() {
        // SBR (5), core 24 kHz (6), stereo, output 48 kHz (3), then LC (2): 0x2B 0x11 0x88 0x00.
        assert_eq!(
            aac_config(2, 24_000, 48_000, 2),
            vec![0x2B, 0x11, 0x88, 0x00]
        );
    }

    #[test]
    fn frame_durations() {
        // AC-3 48 kHz (bsid 8).
        assert_eq!(
            frame_duration(&[0x0B, 0x77, 0, 0, 0x00, 8 << 3]),
            Some(Us(32_000))
        );
        // E-AC-3 48 kHz, 6 blocks / 1 block (bsid 16).
        assert_eq!(
            frame_duration(&[0x0B, 0x77, 0, 0, 0x30, 16 << 3]),
            Some(Us(32_000))
        );
        assert_eq!(
            frame_duration(&[0x0B, 0x77, 0, 0, 0x00, 16 << 3]),
            Some(Us(5_333))
        );
        // DTS core, 16 blocks of 32 at 48 kHz: 512 samples.
        let nblks = 15u8;
        let dts = [
            0x7F,
            0xFE,
            0x80,
            0x01,
            0xFC | (nblks >> 6),
            (nblks & 63) << 2,
            0,
            0,
            13 << 2,
        ];
        assert_eq!(frame_duration(&dts), Some(Us(10_666)));
        assert_eq!(frame_duration(&[1, 2, 3]), None);
        // TrueHD major sync at 48, 96 and 44.1 kHz.
        let truehd = |code: u8| [0x50, 0x00, 0, 0, 0xF8, 0x72, 0x6F, 0xBA, code << 4];
        assert_eq!(frame_duration(&truehd(0)), Some(Us(833)));
        assert_eq!(frame_duration(&truehd(1)), Some(Us(833)));
        assert_eq!(frame_duration(&truehd(2)), Some(Us(833)));
        assert_eq!(frame_duration(&truehd(8)), Some(Us(907)));
    }

    fn dts_track(codec_id: &str, channels: u16) -> Track {
        Track {
            id: 0,
            kind: crate::media::Kind::Audio,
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
            audio: Some(crate::media::AudioParams {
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

    /// Writes bits big-endian, for building headers.
    fn bits(fields: &[(u32, usize)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0;
        for &(v, n) in fields {
            for i in (0..n).rev() {
                if at % 8 == 0 {
                    out.push(0);
                }
                let bit = (v >> i) & 1;
                *out.last_mut().unwrap() |= (bit as u8) << (7 - at % 8);
                at += 1;
            }
        }
        out.resize(out.len() + 8, 0);
        out
    }

    #[test]
    fn finds_atmos_in_eac3() {
        // 5.1, 6 blocks, no metadata, then addbsi = [1]: the Atmos (JOC) flag.
        let head = |addbsie: u32| {
            let mut f = vec![0x0B, 0x77];
            f.extend(bits(&[
                (0, 2),    // strmtyp
                (0, 3),    // substreamid
                (100, 11), // frmsiz
                (0, 2),    // fscod 48 kHz
                (3, 2),    // numblkscod: 6 blocks
                (7, 3),    // acmod 3/2
                (1, 1),    // lfeon
                (16, 5),   // bsid
                (31, 5),   // dialnorm
                (0, 1),    // compre
                (0, 1),    // mixmdate
                (0, 1),    // infomdate
                (addbsie, 1),
                (0, 6), // addbsil: one byte
                (1, 8), // flag_ec3_extension_type_a
            ]));
            f
        };
        assert!(eac3_atmos(&head(1)));
        assert!(!eac3_atmos(&head(0)));
        // A real DD+ frame from ffmpeg's encoder: no Atmos.
        let plain = [
            0x0B, 0x77, 0x01, 0x7F, 0x34, 0x87, 0xC0, 0x00, 0x20, 0x84, 0, 0, 0, 0, 0, 0,
        ];
        assert!(!eac3_atmos(&plain));
        assert!(!eac3_atmos(&[0x0B, 0x77, 0]));
    }
}
