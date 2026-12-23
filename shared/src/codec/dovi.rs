//! Dolby Vision profile 7 to profile 8.1, packet by packet.
//!
//! A profile 7 film (a Blu-ray remux) carries three things per picture: the HDR10 base layer,
//! an enhancement layer (NAL type 63) and the RPU, Dolby's metadata (NAL type 62). Most TVs
//! that decode Dolby Vision only take profile 8.1: the base layer and an RPU that doesn't ask
//! for an enhancement layer. The conversion is exactly what `dovi_tool -m 2 convert` does
//! (and is checked against it byte for byte):
//!
//! - every enhancement layer NAL unit is dropped;
//! - in each RPU, `el_spatial_resampling_filter_flag` becomes 0 and `disable_residual_flag`
//!   1, so `nlq_method_idc`, the NLQ pivots and the NLQ (residual) data are left out;
//! - the display management matrices become profile 8.1's, and `signal_color_space` 0;
//! - with a full enhancement layer (FEL) the mapping was made for the residual that is now
//!   gone, so it becomes the identity; a minimal one (MEL) keeps its mapping as it is;
//! - everything else is kept bit for bit, the display management metadata with all its
//!   extension blocks (CM v2.9 and v4.0) included, realigned where its alignment moved;
//! - the RPU gets a new CRC-32 (MPEG-2) and fresh emulation prevention.
//!
//! The RPU is parsed only as far as needed to find those pieces; what lies between them is
//! copied as bits. An RPU that can't be read is passed on as it came (and counted).

use super::bits::{escape, unescape, BitReader, BitWriter};
use super::nal::{self, hevc_type};
use crate::error::{Error, Result};

/// NAL unit types (HEVC): Dolby's RPU, and the enhancement layer.
pub const NAL_RPU: u8 = 62;
const NAL_EL: u8 = 63;
/// The byte every RPU payload starts with, and the one it ends with.
const RPU_PREFIX: u8 = 0x19;
const RPU_END: u8 = 0x80;

/// CRC-32 as MPEG-2 (and Dolby's RPU) computes it: polynomial 0x04C11DB7, initial value
/// all ones, not reflected, no final XOR.
fn crc32_mpeg2(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = (i as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 {
                    (c << 1) ^ 0x04C1_1DB7
                } else {
                    c << 1
                };
            }
            *e = c;
        }
        t
    });
    data.iter().fold(0xFFFF_FFFF, |crc, &b| {
        (crc << 8) ^ t[((crc >> 24) as u8 ^ b) as usize]
    })
}

/// What the sequence header said last; RPUs without one go by it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SeqInfo {
    pub coefficient_data_type: u8,
    pub coefficient_log2_denom: u32,
    pub bl_bit_depth_minus8: u32,
    pub el_bit_depth_minus8: u32,
    pub disable_residual: bool,
}

impl SeqInfo {
    /// Bits of a coefficient's fractional part.
    fn frac_bits(&self) -> u32 {
        if self.coefficient_data_type == 0 {
            self.coefficient_log2_denom
        } else {
            32
        }
    }
}

/// A piece of the payload (in bits, after the 0x19 prefix) written differently.
struct Cut {
    from: usize,
    to: usize,
    /// None: these bits were alignment, so zeros up to the next byte of the new payload.
    with: Option<BitWriter>,
}

impl Cut {
    fn put(from: usize, to: usize, with: BitWriter) -> Cut {
        let with = Some(with);
        Cut { from, to, with }
    }
    fn drop(from: usize, to: usize) -> Cut {
        Cut::put(from, to, BitWriter::default())
    }
}

/// The YCbCr to RGB and RGB to LMS matrices (and offsets) of profile 8.1, which the
/// conversion puts in every RPU's display management data, as `dovi_tool` does.
const P81_YCC_TO_RGB: [i16; 9] = [9574, 0, 13802, 9574, -1540, -5348, 9574, 17610, 0];
const P81_YCC_OFFSETS: [u32; 3] = [16_777_216, 134_217_728, 134_217_728];
const P81_RGB_TO_LMS: [i16; 9] = [7222, 8771, 390, 2654, 12430, 1300, 0, 422, 15962];

/// Limits from the RPU syntax; anything beyond means it is being misread.
const MAX_PIECES: u64 = 8;
const NLQ_PIVOTS: usize = 2;

/// Passes over the zeros up to the next whole byte.
fn align(r: &mut BitReader) -> Option<()> {
    while !r.pos().is_multiple_of(8) {
        if r.bit()? {
            return None;
        }
    }
    Some(())
}

fn coef_signed(r: &mut BitReader, s: &SeqInfo) -> Option<()> {
    if s.coefficient_data_type == 0 {
        r.se()?;
    }
    r.skip(s.frac_bits() as usize)
}

/// An unsigned coefficient's (integer part, fraction).
fn coef_unsigned(r: &mut BitReader, s: &SeqInfo) -> Option<(u64, u64)> {
    let int = if s.coefficient_data_type == 0 {
        r.ue()?
    } else {
        0
    };
    Some((int, r.bits(s.frac_bits())?))
}

/// The identity mapping of profile 8.1 (`dovi_tool`'s `set_empty_p81_mapping`): per
/// component one piece from 0 to 1023, the polynomial `0 + 1·x`. Returns (pivots, curves).
fn identity_mapping(s: &SeqInfo) -> (BitWriter, BitWriter) {
    let bl = s.bl_bit_depth_minus8 + 8;
    let frac = s.frac_bits();
    let (mut pivots, mut curves) = (BitWriter::default(), BitWriter::default());
    for _ in 0..3 {
        pivots.ue(0);
        pivots.bits(bl, 0);
        pivots.bits(bl, 1023);
        curves.ue(0); // mapping_idc: polynomial
        curves.ue(0); // poly_order_minus1
        curves.bit(false); // linear_interp_flag
        for int in [0, 1] {
            if s.coefficient_data_type == 0 {
                curves.se(int);
            }
            curves.bits(frac, 0);
        }
    }
    (pivots, curves)
}

/// Walks one RPU payload (prefix byte removed, CRC and end byte cut off) and lists what
/// changes for profile 8.1: nothing in an RPU of a kind this doesn't convert. None: it can't be
/// read.
fn plan(p: &[u8], seq: &mut Option<SeqInfo>) -> Option<Vec<Cut>> {
    let mut r = BitReader::new(p);
    let mut cuts = Vec::new();
    let rpu_type = r.bits(6)?;
    let rpu_format = r.bits(11)?;
    if rpu_type != 2 {
        return Some(Vec::new());
    }
    let has_el = rpu_format & 0x700 == 0;
    let profile = r.bits(4)?;
    let _level = r.bits(4)?;
    if profile != 1 {
        return Some(Vec::new()); // profile 5 (or other): nothing to do here
    }
    let mut compressed_dm = false;
    if r.bit()? {
        // vdr_seq_info
        let _chroma_resampling_explicit_filter_flag = r.bit()?;
        let mut s = SeqInfo {
            coefficient_data_type: r.bits(2)? as u8,
            ..SeqInfo::default()
        };
        match s.coefficient_data_type {
            0 => {
                s.coefficient_log2_denom = r.ue()? as u32;
                if s.coefficient_log2_denom > 32 {
                    return None; // bad coefficient precision
                }
            }
            1 => {}
            _ => return None,
        }
        let _vdr_rpu_normalized_idc = r.bits(2)?;
        let _bl_video_full_range_flag = r.bit()?;
        if has_el {
            s.bl_bit_depth_minus8 = r.ue()? as u32;
            // The low 8 bits; the next ones are the extended mapping indicator.
            s.el_bit_depth_minus8 = (r.ue()? & 0xFF) as u32;
            let _vdr_bit_depth_minus8 = r.ue()?;
            if s.bl_bit_depth_minus8 > 8 || s.el_bit_depth_minus8 > 8 {
                return None; // bad bit depth
            }
            let _spatial_resampling_filter_flag = r.bit()?;
            compressed_dm = r.bits(3)? == 1;
            let at = r.pos();
            r.bit()?; // el_spatial_resampling_filter_flag
            s.disable_residual = r.bit()?;
            let mut w = BitWriter::default();
            w.bit(false);
            w.bit(true);
            cuts.push(Cut::put(at, at + 2, w));
        } else {
            s.disable_residual = true;
        }
        *seq = Some(s);
    }
    let s = (*seq)?;
    let bl = s.bl_bit_depth_minus8 as usize + 8;
    let dm_present = r.bit()?;
    if r.bit()? {
        let _prev_vdr_rpu_id = r.ue()?;
    } else {
        let _vdr_rpu_id = r.ue()?;
        let _mapping_color_space = r.ue()?;
        let _mapping_chroma_format_idc = r.ue()?;
        let pivots_at = r.pos();
        let mut pieces = [0u64; 3];
        for n in pieces.iter_mut() {
            *n = r.ue()? + 1;
            if *n > MAX_PIECES {
                return None; // too many pivots
            }
            r.skip((*n as usize + 1) * bl)?;
        }
        let pivots_end = r.pos();
        let nlq = has_el && !s.disable_residual;
        if nlq {
            // nlq_method_idc and the NLQ pivots go.
            let at = r.pos();
            if r.bits(3)? != 0 {
                return None; // NLQ method
            }
            r.skip(NLQ_PIVOTS * bl)?;
            cuts.push(Cut::drop(at, r.pos()));
        }
        // Partitions: always one in 8.1.
        let at = r.pos();
        let (nx, ny) = (r.ue()?, r.ue()?);
        if nx != 0 || ny != 0 {
            let mut w = BitWriter::default();
            w.ue(0);
            w.ue(0);
            cuts.push(Cut::put(at, r.pos(), w));
        }
        // rpu_data_mapping
        let curves_at = r.pos();
        for &n in &pieces {
            for _ in 0..n {
                match r.ue()? {
                    0 => {
                        let order = r.ue()?;
                        if order > 1 {
                            return None; // polynomial order too high
                        }
                        if order == 0 && r.bit()? {
                            return None; // with linear interpolation
                        }
                        for _ in 0..order + 2 {
                            coef_signed(&mut r, &s)?;
                        }
                    }
                    1 => {
                        let order = r.bits(2)?;
                        if order > 2 {
                            return None; // MMR order
                        }
                        coef_signed(&mut r, &s)?;
                        for _ in 0..(order + 1) * 7 {
                            coef_signed(&mut r, &s)?;
                        }
                    }
                    _ => return None,
                }
            }
        }
        let curves_end = r.pos();
        if nlq {
            // rpu_data_nlq: one pivot per component, linear dead zone. A full enhancement
            // layer (FEL) means the mapping was made to work with the residual, which is
            // gone: the mapping becomes the identity, as `dovi_tool -m 2` does. A minimal
            // one (MEL) keeps its mapping.
            let start = r.pos();
            let mut mel = true;
            for _ in 0..3 {
                let offset = r.bits(s.el_bit_depth_minus8 + 8)?;
                let in_max = coef_unsigned(&mut r, &s)?;
                let slope = coef_unsigned(&mut r, &s)?;
                let threshold = coef_unsigned(&mut r, &s)?;
                // As `dovi_tool` judges it: with floating-point coefficients there is no
                // integer part, so it never reads as minimal.
                mel &= offset == 0 && in_max == (1, 0) && slope == (0, 0) && threshold == (0, 0);
            }
            cuts.push(Cut::drop(start, r.pos()));
            if !mel {
                let (pivots, curves) = identity_mapping(&s);
                cuts.push(Cut::put(pivots_at, pivots_end, pivots));
                cuts.push(Cut::put(curves_at, curves_end, curves));
                cuts.sort_by_key(|c| c.from);
            }
        }
    }
    if dm_present {
        dm_payload(&mut r, &mut cuts, compressed_dm)?;
    }
    // Alignment, then anything else before the CRC, which goes along as it is.
    let end = r.pos();
    align(&mut r)?;
    cuts.push(Cut::drop(end, r.pos()));
    Some(cuts)
}

/// vdr_dm_data_payload: the matrices (set to 8.1's), the signal description, then the CM
/// v2.9 extension blocks and, when there is room for them, the CM v4.0 ones.
fn dm_payload(r: &mut BitReader, cuts: &mut Vec<Cut>, compressed: bool) -> Option<()> {
    r.ue()?; // affected_dm_metadata_id
    r.ue()?; // current_dm_metadata_id
    r.ue()?; // scene_refresh_flag
    if !compressed {
        let at = r.pos();
        r.skip(9 * 16 + 3 * 32 + 9 * 16)?;
        let mut w = BitWriter::default();
        for c in P81_YCC_TO_RGB {
            w.bits(16, c as u16 as u64);
        }
        for o in P81_YCC_OFFSETS {
            w.bits(32, o as u64);
        }
        for c in P81_RGB_TO_LMS {
            w.bits(16, c as u16 as u64);
        }
        cuts.push(Cut::put(at, r.pos(), w));
        // signal_eotf and its parameters, signal_bit_depth.
        r.skip(16 + 16 + 16 + 32 + 5)?;
        // signal_color_space: 0 (YCbCr).
        let at = r.pos();
        r.skip(2)?;
        let mut w = BitWriter::default();
        w.bits(2, 0);
        cuts.push(Cut::put(at, at + 2, w));
        // Chroma format, range; source_min_pq, source_max_pq, source_diagonal.
        r.skip(2 + 2 + 12 + 12 + 10)?;
    }
    ext_blocks(r, cuts)?;
    if r.left() >= 16 {
        ext_blocks(r, cuts)?;
    }
    Some(())
}

fn ext_blocks(r: &mut BitReader, cuts: &mut Vec<Cut>) -> Option<()> {
    let n = r.ue()?;
    if n > 255 {
        return None; // too many extension blocks
    }
    let at = r.pos();
    align(r)?;
    cuts.push(Cut {
        from: at,
        to: r.pos(),
        with: None,
    });
    for _ in 0..n {
        let len = r.ue()?;
        let _level = r.bits(8)?;
        r.skip(usize::try_from(len).ok()?.checked_mul(8)?)?;
    }
    Some(())
}

/// One RPU NAL unit (2-byte header included, emulation prevention in place) as profile 8.1,
/// exactly as `dovi_tool -m 2` writes it. Ok(None): it already is one (or isn't an RPU of
/// the kind this changes); leave it as it is.
pub fn convert_rpu(nal: &[u8], seq: &mut Option<SeqInfo>) -> Result<Option<Vec<u8>>> {
    if nal.len() < 3 || hevc_type(nal[0]) != NAL_RPU {
        return Ok(None);
    }
    let mut rbsp = unescape(&nal[2..]);
    while rbsp.last() == Some(&0) {
        rbsp.pop(); // trailing zero bytes after the unit
    }
    if rbsp.len() < 7 || rbsp[0] != RPU_PREFIX || rbsp[rbsp.len() - 1] != RPU_END {
        return Err(Error::malformed("not a Dolby Vision RPU"));
    }
    let payload = &rbsp[1..rbsp.len() - 5];
    let crc = u32::from_be_bytes(rbsp[rbsp.len() - 5..rbsp.len() - 1].try_into().unwrap());
    if crc32_mpeg2(payload) != crc {
        return Err(Error::malformed("Dolby Vision RPU: CRC mismatch"));
    }
    let cuts = plan(payload, seq).ok_or_else(|| Error::malformed("unreadable Dolby Vision RPU"))?;
    let mut w = BitWriter::default();
    let mut at = 0;
    for cut in &cuts {
        w.copy(payload, at, cut.from);
        match &cut.with {
            Some(with) => w.append(with),
            None => w.align(),
        }
        at = cut.to;
    }
    w.copy(payload, at, payload.len() * 8);
    w.align();
    if w.out == payload {
        return Ok(None);
    }
    let mut out_rbsp = Vec::with_capacity(w.out.len() + 6);
    out_rbsp.push(RPU_PREFIX);
    out_rbsp.extend_from_slice(&w.out);
    out_rbsp.extend_from_slice(&crc32_mpeg2(&w.out).to_be_bytes());
    out_rbsp.push(RPU_END);
    let mut out = nal[..2].to_vec();
    out.extend_from_slice(&escape(&out_rbsp));
    Ok(Some(out))
}

/// Converts access units of a profile 7 stream to profile 8.1 as they pass: length-prefixed
/// (`length_size` bytes, as MP4 and Matroska hold them) or with start codes.
#[derive(Debug, Default)]
pub struct P7ToP81 {
    length_size: usize,
    seq: Option<SeqInfo>,
    /// RPUs rewritten, and ones passed on as they came because they couldn't be read.
    pub converted: u64,
    pub failed: u64,
    /// Enhancement layer units dropped.
    pub el_dropped: u64,
}

impl P7ToP81 {
    /// `length_size` 0: start codes.
    pub fn new(length_size: usize) -> P7ToP81 {
        P7ToP81 {
            length_size,
            ..P7ToP81::default()
        }
    }

    /// Converts one access unit in place. The picture itself comes before the enhancement
    /// layer and the RPU, so it isn't moved: only what follows the first of those is written
    /// again.
    pub fn convert(&mut self, data: &mut Vec<u8>) {
        let ls = self.length_size;
        let by_length = nal::split_length_prefixed(data, ls);
        let start_codes = by_length.is_none();
        let units = match by_length {
            Some(units) => units,
            // Read as start codes only when it has them: a damaged length-prefixed unit is
            // passed on as it came, not rebuilt from start codes found by chance in its data.
            None if ls == 0 || nal::starts_with_start_code(data) => nal::split_annexb(data),
            None => return,
        };
        let dolby = |&(s, e): &(usize, usize)| s < e && hevc_type(data[s]) >= NAL_RPU;
        let Some(first) = units.iter().position(dolby) else {
            return;
        };
        let mut tail = Vec::new();
        for &(s, e) in units[first..].iter().filter(|(s, e)| s < e) {
            let mut unit = &data[s..e];
            let new;
            match hevc_type(unit[0]) {
                NAL_EL => {
                    self.el_dropped += 1;
                    continue;
                }
                NAL_RPU => match convert_rpu(unit, &mut self.seq) {
                    Ok(Some(rpu)) => {
                        self.converted += 1;
                        new = rpu;
                        unit = &new;
                    }
                    Ok(None) => {}
                    Err(_) => self.failed += 1,
                },
                _ => {}
            }
            if start_codes {
                tail.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                tail.extend_from_slice(&(unit.len() as u32).to_be_bytes()[4 - ls..]);
            }
            tail.extend_from_slice(unit);
        }
        let keep = match first {
            0 => 0,
            n => units[n - 1].1,
        };
        data.truncate(keep);
        data.extend_from_slice(&tail);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What a test RPU holds: enough to exercise every path the converter reads.
    #[derive(Clone, Debug)]
    pub struct Rpu {
        pub seq: bool,
        pub coefficient_data_type: u8,
        pub denom: u32,
        pub use_prev: bool,
        /// A minimal enhancement layer (its NLQ does nothing), rather than a full one.
        pub mel: bool,
        /// Mapping pieces per component: Some(order) polynomial, None MMR.
        pub mapping: [Vec<Option<u64>>; 3],
        pub dm: bool,
        /// Display management data in its short form (`reserved_zero_3bits` 1).
        pub compressed_dm: bool,
        /// Extension blocks (level, payload bytes) for CM v2.9 and v4.0.
        pub cmv29: Vec<(u8, Vec<u8>)>,
        pub cmv40: Vec<(u8, Vec<u8>)>,
    }

    impl Default for Rpu {
        fn default() -> Self {
            Rpu {
                seq: true,
                coefficient_data_type: 0,
                denom: 23,
                use_prev: false,
                mel: false,
                mapping: [vec![Some(1)], vec![None], vec![None]],
                dm: true,
                compressed_dm: false,
                // Real block sizes: L1 5, L2 11, L5 7, L6 8; L3 5, L254 2.
                cmv29: vec![
                    (1, vec![0x00, 0x00, 0x7F, 0xF5, 0x50]),
                    (
                        2,
                        vec![
                            0x0B, 0x6A, 0x80, 0x00, 0x08, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00,
                        ],
                    ),
                    (5, vec![0, 0, 0, 0, 0, 0, 0]),
                    (6, vec![0x03, 0xE8, 0x00, 0x01, 0x03, 0xE8, 0x01, 0x90]),
                ],
                cmv40: vec![
                    (3, vec![0x80, 0x08, 0x00, 0x80, 0x00]),
                    (254, vec![0x00, 0x02]),
                ],
            }
        }
    }

    impl Rpu {
        /// The payload (after the prefix byte, before the CRC) as a profile 7 encoder writes
        /// it, or with `p8` as `dovi_tool -m 2` writes its conversion.
        pub fn payload(&self, p8: bool) -> Vec<u8> {
            let mut w = BitWriter::default();
            w.bits(6, 2); // rpu_type
            w.bits(11, 18); // rpu_format
            w.bits(4, 1); // vdr_rpu_profile
            w.bits(4, 0); // vdr_rpu_level
            w.bit(self.seq);
            let residual = !p8;
            // A full enhancement layer's mapping is replaced by the identity.
            let identity = p8 && !(self.mel && self.coefficient_data_type == 0);
            if self.seq {
                w.bit(false); // chroma_resampling_explicit_filter_flag
                w.bits(2, self.coefficient_data_type as u64);
                if self.coefficient_data_type == 0 {
                    w.ue(self.denom as u64);
                }
                w.bits(2, 1); // vdr_rpu_normalized_idc
                w.bit(false); // bl_video_full_range_flag
                w.ue(2); // bl_bit_depth_minus8
                w.ue(2); // el_bit_depth_minus8
                w.ue(4); // vdr_bit_depth_minus8
                w.bit(false); // spatial_resampling_filter_flag
                w.bits(3, u64::from(self.compressed_dm));
                w.bit(residual); // el_spatial_resampling_filter_flag
                w.bit(!residual); // disable_residual_flag
            }
            w.bit(self.dm);
            w.bit(self.use_prev);
            let frac = if self.coefficient_data_type == 0 {
                self.denom
            } else {
                32
            };
            let mask = if frac == 64 {
                u64::MAX
            } else {
                (1u64 << frac) - 1
            };
            let coef = |w: &mut BitWriter, v: i64| {
                if self.coefficient_data_type == 0 {
                    w.se(v);
                }
                w.bits(frac, 0x2A_AAAA & mask);
            };
            if self.use_prev {
                w.ue(0);
            } else {
                w.ue(0); // vdr_rpu_id
                w.ue(0); // mapping_color_space
                w.ue(0); // mapping_chroma_format_idc
                for pieces in &self.mapping {
                    if identity {
                        w.ue(0);
                        w.bits(10, 0);
                        w.bits(10, 1023);
                        continue;
                    }
                    w.ue(pieces.len() as u64 - 1);
                    for i in 0..pieces.len() + 1 {
                        w.bits(10, (i as u64 * 1023) / pieces.len() as u64);
                    }
                }
                if residual {
                    w.bits(3, 0); // nlq_method_idc: linear dead zone
                    w.bits(10, 0); // nlq_pred_pivot_value
                    w.bits(10, 1023);
                }
                w.ue(0); // num_x_partitions_minus1
                w.ue(0);
                for pieces in &self.mapping {
                    if identity {
                        w.ue(0);
                        w.ue(0);
                        w.bit(false);
                        for int in [0, 1] {
                            if self.coefficient_data_type == 0 {
                                w.se(int);
                            }
                            w.bits(frac, 0);
                        }
                        continue;
                    }
                    for piece in pieces {
                        match piece {
                            Some(order) => {
                                w.ue(0);
                                w.ue(*order);
                                if *order == 0 {
                                    w.bit(false);
                                }
                                for c in 0..order + 2 {
                                    coef(&mut w, c as i64 - 1);
                                }
                            }
                            None => {
                                w.ue(1);
                                w.bits(2, 2); // mmr_order_minus1: 3rd order
                                coef(&mut w, -2);
                                for c in 0..21 {
                                    coef(&mut w, c % 5 - 2);
                                }
                            }
                        }
                    }
                }
                if residual {
                    let int = |w: &mut BitWriter, v: u64| {
                        if self.coefficient_data_type == 0 {
                            w.ue(v);
                        }
                    };
                    for _ in 0..3 {
                        let one = u64::from(self.coefficient_data_type == 0);
                        if self.mel {
                            w.bits(10, 0); // nlq_offset
                            int(&mut w, one);
                            w.bits(frac, 0);
                            for _ in 0..2 {
                                int(&mut w, 0);
                                w.bits(frac, 0);
                            }
                        } else {
                            w.bits(10, 512);
                            int(&mut w, 1);
                            w.bits(frac, 0x1F & mask);
                            for _ in 0..2 {
                                int(&mut w, 0);
                                w.bits(frac, 0x1555 & mask);
                            }
                        }
                    }
                }
            }
            if self.dm {
                w.ue(0); // affected_dm_metadata_id
                w.ue(0);
                w.ue(1); // scene_refresh_flag
                if !self.compressed_dm {
                    if p8 {
                        for c in P81_YCC_TO_RGB {
                            w.bits(16, c as u16 as u64);
                        }
                        for o in P81_YCC_OFFSETS {
                            w.bits(32, o as u64);
                        }
                        for c in P81_RGB_TO_LMS {
                            w.bits(16, c as u16 as u64);
                        }
                    } else {
                        for i in 0..9 {
                            w.bits(16, 8192 + i);
                        }
                        for _ in 0..3 {
                            w.bits(32, 1 << 28);
                        }
                        for i in 0..9 {
                            w.bits(16, 4096 * (i % 3 + 1));
                        }
                    }
                    w.bits(16, 65535); // signal_eotf
                    w.bits(16, 0);
                    w.bits(16, 0);
                    w.bits(32, 0);
                    w.bits(5, 12); // signal_bit_depth
                    w.bits(2, if p8 { 0 } else { 2 }); // signal_color_space
                    w.bits(2, 0);
                    w.bits(2, 0);
                    w.bits(12, 7); // source_min_pq
                    w.bits(12, 3079);
                    w.bits(10, 42);
                }
                let groups: &[&Vec<(u8, Vec<u8>)>] = if self.cmv40.is_empty() {
                    &[&self.cmv29]
                } else {
                    &[&self.cmv29, &self.cmv40]
                };
                for blocks in groups {
                    w.ue(blocks.len() as u64);
                    w.align();
                    for (level, data) in blocks.iter() {
                        w.ue(data.len() as u64);
                        w.bits(8, *level as u64);
                        for &b in data {
                            w.bits(8, b as u64);
                        }
                    }
                }
            }
            w.align();
            w.out
        }

        /// The whole NAL unit: header, prefix, payload, CRC, end byte, escaped.
        pub fn nal(&self, p8: bool) -> Vec<u8> {
            wrap(&self.payload(p8))
        }
    }

    pub fn wrap(payload: &[u8]) -> Vec<u8> {
        let mut rbsp = vec![RPU_PREFIX];
        rbsp.extend_from_slice(payload);
        rbsp.extend_from_slice(&crc32_mpeg2(payload).to_be_bytes());
        rbsp.push(RPU_END);
        let mut nal = vec![NAL_RPU << 1, 1];
        nal.extend_from_slice(&escape(&rbsp));
        nal
    }

    #[test]
    fn crc_is_mpeg2() {
        // The CRC-32/MPEG-2 check value.
        assert_eq!(crc32_mpeg2(b"123456789"), 0x0376_E6E7);
        assert_eq!(crc32_mpeg2(b""), 0xFFFF_FFFF);
    }

    /// The conversion of `rpu` equals the same RPU written as profile 8.1 from the start.
    fn converts_like_a_p8_encoder(rpu: &Rpu) {
        let mut seq = None;
        let out = convert_rpu(&rpu.nal(false), &mut seq)
            .unwrap()
            .expect("converted");
        assert_eq!(out, rpu.nal(true), "{rpu:?}");
        // And a second pass leaves it alone: it is 8.1 now.
        let mut seq = None;
        assert_eq!(convert_rpu(&out, &mut seq).unwrap(), None);
    }

    #[test]
    fn a_p7_rpu_becomes_the_p81_rpu_bit_for_bit() {
        converts_like_a_p8_encoder(&Rpu::default());
        // A minimal enhancement layer keeps its mapping; floating-point coefficients; the
        // short form of the display management data.
        converts_like_a_p8_encoder(&Rpu {
            mel: true,
            ..Rpu::default()
        });
        converts_like_a_p8_encoder(&Rpu {
            mel: true,
            coefficient_data_type: 1,
            ..Rpu::default()
        });
        converts_like_a_p8_encoder(&Rpu {
            compressed_dm: true,
            ..Rpu::default()
        });
        converts_like_a_p8_encoder(&Rpu {
            coefficient_data_type: 1,
            ..Rpu::default()
        });
        // Several pieces per component, polynomial orders 0-1 and MMR mixed.
        converts_like_a_p8_encoder(&Rpu {
            mel: true,
            mapping: [
                vec![Some(0), Some(1), Some(1), None],
                vec![None, Some(1)],
                vec![Some(1), None, None],
            ],
            ..Rpu::default()
        });
        // No DM metadata; and DM with only CM v2.9 blocks.
        converts_like_a_p8_encoder(&Rpu {
            dm: false,
            ..Rpu::default()
        });
        converts_like_a_p8_encoder(&Rpu {
            cmv40: vec![],
            ..Rpu::default()
        });
        // Every denominator from tiny to 32 bits shifts the bits differently.
        for denom in [1, 7, 8, 13, 23, 31, 32] {
            for mel in [false, true] {
                converts_like_a_p8_encoder(&Rpu {
                    denom,
                    mel,
                    ..Rpu::default()
                });
            }
        }
    }

    #[test]
    fn the_dm_metadata_and_extension_blocks_survive_whole() {
        let rpu = Rpu::default();
        let mut seq = None;
        let out = convert_rpu(&rpu.nal(false), &mut seq).unwrap().unwrap();
        let body = unescape(&out[2..]);
        // Every extension block's payload is still there, in order (blocks after the first
        // sit at any bit offset).
        let bits = |b: &[u8]| -> Vec<bool> {
            b.iter()
                .flat_map(|x| (0..8).rev().map(move |i| (x >> i) & 1 == 1))
                .collect()
        };
        let hay = bits(&body);
        let mut from = 0;
        for (_, data) in rpu.cmv29.iter().chain(&rpu.cmv40) {
            let needle = bits(data);
            let at = hay[from..]
                .windows(needle.len())
                .position(|w| w == &needle[..])
                .unwrap_or_else(|| panic!("block {data:02X?} lost"));
            from += at + needle.len();
        }
        // The CRC is right and the unit ends with 0x80.
        let n = body.len();
        assert_eq!(body[n - 1], RPU_END);
        let crc = u32::from_be_bytes(body[n - 5..n - 1].try_into().unwrap());
        assert_eq!(crc, crc32_mpeg2(&body[1..n - 5]));
        // The converted header says: no enhancement layer resampling, residual disabled.
        let mut r = BitReader::new(&body[1..]);
        r.skip(6 + 11 + 4 + 4).unwrap();
        assert!(r.bit().unwrap()); // seq info
        r.bit().unwrap();
        assert_eq!(r.bits(2).unwrap(), 0);
        assert_eq!(r.ue().unwrap(), 23);
        r.skip(3).unwrap();
        assert_eq!(
            (r.ue().unwrap(), r.ue().unwrap(), r.ue().unwrap()),
            (2, 2, 4)
        );
        r.skip(4).unwrap();
        assert!(!r.bit().unwrap(), "el_spatial_resampling_filter_flag");
        assert!(r.bit().unwrap(), "disable_residual_flag");
    }

    #[test]
    fn rpus_without_a_sequence_header_follow_the_last_one() {
        let first = Rpu::default();
        let next = Rpu {
            seq: false,
            ..Rpu::default()
        };
        let mut seq = None;
        // Alone, it can't be read.
        assert!(convert_rpu(&next.nal(false), &mut seq).is_err());
        convert_rpu(&first.nal(false), &mut seq).unwrap().unwrap();
        // After a header saying residual is on: its NLQ is cut out too.
        let out = convert_rpu(&next.nal(false), &mut seq).unwrap().unwrap();
        // Written as 8.1 it has no NLQ: the same bits.
        assert_eq!(out, next.nal(true));
    }

    #[test]
    fn reused_rpus_only_change_their_flags() {
        let rpu = Rpu {
            use_prev: true,
            ..Rpu::default()
        };
        converts_like_a_p8_encoder(&rpu);
    }

    #[test]
    fn bad_rpus_are_refused_not_mangled() {
        let mut nal = Rpu::default().nal(false);
        let n = nal.len();
        nal[n - 3] ^= 0x10; // the CRC
        assert!(convert_rpu(&nal, &mut None).is_err());
        // Cut short.
        let nal = Rpu::default().nal(false);
        assert!(convert_rpu(&nal[..nal.len() / 2], &mut None).is_err());
        // Not an RPU at all.
        assert_eq!(convert_rpu(&[0x40, 1, 2, 3], &mut None).unwrap(), None);
    }

    fn lp(units: &[&[u8]], size: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for u in units {
            let n = u.len() as u64;
            for i in (0..size).rev() {
                v.push((n >> (8 * i)) as u8);
            }
            v.extend_from_slice(u);
        }
        v
    }

    #[test]
    fn access_units_lose_the_enhancement_layer_and_keep_the_rest() {
        let slice: &[u8] = &[1 << 1, 1, 0xAF, 0x00, 0x00, 0x03, 0x01];
        let sei: &[u8] = &[39 << 1, 1, 0x05, 0x10];
        let el: &[u8] = &[NAL_EL << 1, 1, 0x7E, 0x55, 0x66];
        let rpu = Rpu::default();
        let (p7, p8) = (rpu.nal(false), rpu.nal(true));
        for size in [4, 2] {
            let mut au = lp(&[sei, slice, el, el, &p7], size);
            let mut f = P7ToP81::new(size);
            f.convert(&mut au);
            assert_eq!(au, lp(&[sei, slice, &p8], size), "length size {size}");
            assert_eq!((f.converted, f.el_dropped, f.failed), (1, 2, 0));
        }
        // Start codes.
        let mut au = Vec::new();
        for u in [sei, slice, el, &p7[..]] {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(u);
        }
        let mut f = P7ToP81::new(0);
        f.convert(&mut au);
        let mut want = Vec::new();
        for u in [sei, slice, &p8[..]] {
            want.extend_from_slice(&[0, 0, 0, 1]);
            want.extend_from_slice(u);
        }
        assert_eq!(au, want);
        // A packet with neither is left exactly as it was.
        let plain = lp(&[sei, slice], 4);
        let mut au = plain.clone();
        P7ToP81::new(4).convert(&mut au);
        assert_eq!(au, plain);
    }

    #[test]
    fn start_codes_are_read_only_when_the_packet_has_them() {
        let slice: &[u8] = &[1 << 1, 1, 0xAF, 0x00, 0x00, 0x03, 0x01];
        let el: &[u8] = &[NAL_EL << 1, 1, 0x7E, 0x55, 0x66];
        let rpu = Rpu::default();
        let (p7, p8) = (rpu.nal(false), rpu.nal(true));
        // Annex B in Matroska (lengths expected, start codes found): still converted.
        let mut au = Vec::new();
        for u in [slice, el, &p7[..]] {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(u);
        }
        let mut f = P7ToP81::new(4);
        f.convert(&mut au);
        let mut want = Vec::new();
        for u in [slice, &p8[..]] {
            want.extend_from_slice(&[0, 0, 0, 1]);
            want.extend_from_slice(u);
        }
        assert_eq!(au, want);
        // A damaged length-prefixed unit holding start-code-like bytes is passed on untouched,
        // not rebuilt around them.
        let mut bad = lp(&[slice], 4);
        bad[3] = 0x7F; // the length now runs past the end
        bad.extend_from_slice(&[0, 0, 1]);
        bad.extend_from_slice(el);
        bad.extend_from_slice(&[0, 0, 1]);
        bad.extend_from_slice(&p7);
        let before = bad.clone();
        let mut f = P7ToP81::new(4);
        f.convert(&mut bad);
        assert_eq!(bad, before);
        assert_eq!((f.converted, f.el_dropped), (0, 0));
    }

    #[test]
    fn an_unreadable_rpu_is_kept_and_counted() {
        let mut bad = Rpu::default().nal(false);
        let n = bad.len();
        bad[n - 2] ^= 1;
        let slice: &[u8] = &[1 << 1, 1, 0xAF];
        let mut au = lp(&[slice, &bad], 4);
        let mut f = P7ToP81::new(4);
        f.convert(&mut au);
        assert_eq!(au, lp(&[slice, &bad], 4));
        assert_eq!(f.failed, 1);
    }

    #[test]
    fn many_rpus_convert_with_escapes_in_the_middle() {
        // Payloads full of zero runs make the escape bytes move once bits shift.
        for denom in 1..=32 {
            let rpu = Rpu {
                denom,
                mel: denom % 2 == 0,
                cmv29: vec![(1, vec![0, 0, 0, 0, 0, 3]), (2, vec![0, 0, 1, 0, 0, 2])],
                cmv40: vec![(254, vec![0, 0])],
                ..Rpu::default()
            };
            converts_like_a_p8_encoder(&rpu);
        }
    }

    /// RPUs made by this module's test encoder (FEL and MEL, CM v2.9 and v4.0, short
    /// display management data, reused mappings, floating-point coefficients), and what
    /// `dovi_tool` 2.3.4 `editor` with `{"mode": 2}` made of them. The conversion must
    /// match it byte for byte.
    #[test]
    fn matches_dovi_tool_mode_2_byte_for_byte() {
        let data = |n: &str| {
            std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/data")
                    .join(n),
            )
            .unwrap()
        };
        let split = |b: Vec<u8>| -> Vec<Vec<u8>> {
            super::super::nal::split_annexb(&b)
                .into_iter()
                .map(|(s, e)| b[s..e].to_vec())
                .collect()
        };
        let p7 = split(data("dovi-p7.rpu"));
        let want = split(data("dovi-p81-dovi_tool.rpu"));
        assert_eq!((p7.len(), want.len()), (40, 40));
        let mut seq = None;
        for (i, (rpu, want)) in p7.iter().zip(&want).enumerate() {
            // The files hold RPUs without their 2-byte NAL header.
            let mut nal = vec![NAL_RPU << 1, 1];
            nal.extend_from_slice(rpu);
            let out = convert_rpu(&nal, &mut seq).unwrap().unwrap();
            assert_eq!(&out[2..], &want[..], "RPU {i}");
        }
    }

    #[test]
    fn length_prefixed_conversion_compacts_in_place_without_reallocating() {
        let mut vcl = vec![1 << 1, 1];
        vcl.resize(4096, 0xAB);
        let el = vec![NAL_EL << 1, 1, 0x7E, 0x55, 0x66, 0x77];
        let rpu = Rpu::default();
        let (p7, p8) = (rpu.nal(false), rpu.nal(true));

        let mut au = lp(&[&vcl, &el, &p7], 4);
        let ptr_before = au.as_ptr();
        let mut conv = P7ToP81::new(4);
        conv.convert(&mut au);
        assert_eq!(au, lp(&[&vcl, &p8], 4));
        assert_eq!(au.as_ptr(), ptr_before, "base layer must stay in place");

        // Interleaved EL and RPU before VCL also compacts cleanly.
        let mut interleaved = lp(&[&el, &p7, &vcl], 4);
        let ptr2 = interleaved.as_ptr();
        conv.convert(&mut interleaved);
        assert_eq!(interleaved, lp(&[&p8, &vcl], 4));
        assert_eq!(interleaved.as_ptr(), ptr2);
    }
}
