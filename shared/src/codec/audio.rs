//! What a sound stream's own frames say (how long they play, Atmos, DTS-HD), and the setup
//! bytes a decoder needs for one.

use super::bits::{BitReader, BitWriter};
use crate::media::{Codec, Track};
use crate::time::Us;

/// Does this DTS frame carry a DTS-HD extension substream (sync word 0x64582025), after its
/// core or on its own?
pub fn dts_exss(f: &[u8]) -> bool {
    f.windows(4).any(|w| w == [0x64, 0x58, 0x20, 0x25])
}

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

/// An AudioSpecificConfig, for files that leave it out: audio object `object` (2 is LC) at
/// `rate`, `channels` of it. An `out_rate` other than `rate` is HE-AAC: SBR doubles the
/// core's rate, said outright so no decoder takes the core rate for the real one.
pub fn aac_config(object: u8, rate: u32, out_rate: u32, channels: u16) -> Vec<u8> {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let rate_number = |r: u32| RATES.iter().position(|x| *x == r).unwrap_or(3) as u64;
    let object = u64::from(object);
    let mut w = BitWriter::default();
    let sbr = out_rate != rate && out_rate > 0;
    w.bits(5, if sbr { 5 } else { object });
    w.bits(4, rate_number(rate));
    w.bits(4, u64::from(channels.min(15)));
    if sbr {
        w.bits(4, rate_number(out_rate));
        w.bits(5, object);
    }
    // GASpecificConfig: 1024-sample frames, no core coder, no extension.
    w.bits(3, 0);
    w.out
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
/// bitstream info: two bytes, the flag in the first one's lowest bit and then how complex the
/// sound is (ETSI TS 103 420, 8.3.1). Atmos goes to the TV as its own encoding.
pub fn eac3_atmos(f: &[u8]) -> bool {
    eac3_addbsi(f).is_some_and(|a| a.len() >= 2 && a[0] & 1 == 1)
}

/// The additional bitstream info of an E-AC-3 frame: the fields before it are skipped exactly.
fn eac3_addbsi(f: &[u8]) -> Option<Vec<u8>> {
    let mut b = BitReader::new(f.get(2..)?);
    if f.get(..2)? != [0x0B, 0x77] {
        return None;
    }
    let strmtyp = b.bits(2)?;
    b.skip(3 + 11)?; // substreamid, frmsiz
    let fscod = b.bits(2)?;
    let numblkscod = if fscod == 3 {
        b.skip(2)?;
        3
    } else {
        b.bits(2)?
    };
    let blocks = [1, 2, 3, 6][numblkscod as usize];
    let acmod = b.bits(3)?;
    let lfeon = b.bit()?;
    if b.bits(5)? != 16 {
        return None; // bsid: not E-AC-3
    }
    b.skip(5)?; // dialnorm
    optional(&mut b, 8)?; // compr
    if acmod == 0 {
        b.skip(5)?;
        optional(&mut b, 8)?;
    }
    if strmtyp == 1 {
        optional(&mut b, 16)?; // chanmap
    }
    if b.bit()? {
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
            optional(&mut b, 5)?;
        }
        if strmtyp == 0 {
            optional(&mut b, 6)?; // pgmscl
            if acmod == 0 {
                optional(&mut b, 6)?;
            }
            optional(&mut b, 6)?; // extpgmscl
            match b.bits(2)? {
                1 => b.skip(5)?,
                2 => b.skip(12)?,
                3 => {
                    let len = b.bits(5)? as usize;
                    b.skip((len + 2) * 8)?;
                }
                _ => {}
            }
            if acmod < 2 {
                optional(&mut b, 14)?;
                if acmod == 0 {
                    optional(&mut b, 14)?;
                }
            }
            if b.bit()? {
                // frmmixcfginfoe
                if numblkscod == 0 {
                    b.skip(5)?;
                } else {
                    for _ in 0..blocks {
                        optional(&mut b, 5)?;
                    }
                }
            }
        }
    }
    if b.bit()? {
        // infomdate
        b.skip(5)?;
        if acmod == 2 {
            b.skip(4)?;
        }
        if acmod >= 6 {
            b.skip(2)?;
        }
        optional(&mut b, 8)?; // audprodi
        if acmod == 0 {
            optional(&mut b, 8)?;
        }
        if fscod < 3 {
            b.skip(1)?;
        }
    }
    if strmtyp == 0 && numblkscod != 3 {
        b.skip(1)?; // convsync
    }
    if strmtyp == 2 && (numblkscod == 3 || b.bit()?) {
        b.skip(6)?; // frmsizecod
    }
    if !b.bit()? {
        return Some(Vec::new());
    }
    let len = b.bits(6)? as usize + 1;
    (0..len).map(|_| b.bits(8).map(|x| x as u8)).collect()
}

/// A flag, then `n` bits if it is set.
fn optional(b: &mut BitReader, n: usize) -> Option<()> {
    if b.bit()? {
        b.skip(n)?;
    }
    Some(())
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

    fn bits(fields: &[(u64, u32)]) -> Vec<u8> {
        let mut w = BitWriter::default();
        for &(v, n) in fields {
            w.bits(n, v);
        }
        w.out.extend([0; 8]);
        w.out
    }

    #[test]
    fn finds_atmos_in_eac3() {
        // 5.1, 6 blocks, no metadata, then addbsi: the Atmos (JOC) flag and the complexity.
        let head = |addbsie: u64, flag: u64| {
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
                (1, 6),    // addbsil: two bytes
                (flag, 8), // reserved, flag_ec3_extension_type_a
                (16, 8),   // complexity_index_type_a
            ]));
            f
        };
        assert!(eac3_atmos(&head(1, 1)));
        assert!(!eac3_atmos(&head(1, 0)));
        assert!(!eac3_atmos(&head(0, 1)));
        // A real DD+ frame from ffmpeg's encoder: no Atmos.
        let plain = [
            0x0B, 0x77, 0x01, 0x7F, 0x34, 0x87, 0xC0, 0x00, 0x20, 0x84, 0, 0, 0, 0, 0, 0,
        ];
        assert!(!eac3_atmos(&plain));
        assert!(!eac3_atmos(&[0x0B, 0x77, 0]));
    }
}
