//! H.264 and HEVC bitstreams: the setup records containers store (avcC, hvcC), and turning
//! length-prefixed NAL units into the start-code form hardware decoders want.

use crate::error::{Error, Result};
use crate::media::{Color, HdrStatic};

const START: [u8; 4] = [0, 0, 0, 1];

/// Parameter sets from an avcC record, plus the NAL length size.
pub struct Avc {
    pub length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub profile: u8,
    pub level: u8,
}

pub fn parse_avcc(b: &[u8]) -> Result<Avc> {
    let bad = || Error::malformed("bad avcC");
    if b.len() < 7 || b[0] != 1 {
        return Err(bad());
    }
    let length_size = (b[4] & 3) as usize + 1;
    let mut p = 5;
    let list = |count: usize, p: &mut usize| -> Result<Vec<Vec<u8>>> {
        let mut v = Vec::new();
        for _ in 0..count {
            let n =
                u16::from_be_bytes([*b.get(*p).ok_or_else(bad)?, *b.get(*p + 1).ok_or_else(bad)?])
                    as usize;
            *p += 2;
            v.push(b.get(*p..*p + n).ok_or_else(bad)?.to_vec());
            *p += n;
        }
        Ok(v)
    };
    let nsps = (b[p] & 0x1F) as usize;
    p += 1;
    let sps = list(nsps, &mut p)?;
    let npps = *b.get(p).ok_or_else(bad)? as usize;
    p += 1;
    let pps = list(npps, &mut p)?;
    Ok(Avc {
        length_size,
        sps,
        pps,
        profile: b[1],
        level: b[3],
    })
}

/// Parameter sets from an hvcC record.
pub struct Hvc {
    pub length_size: usize,
    /// VPS, SPS, PPS (and any prefix SEI) in record order.
    pub nals: Vec<Vec<u8>>,
    pub profile: u8,
    pub tier: bool,
    pub level: u8,
    pub bit_depth: u8,
}

/// Luma bit depth from an hvcC record (ISO/IEC 14496-15 byte 17 low 3 bits + 8),
/// falling back to Main 10 profile -> 10 when byte 17 is unset.
pub fn hvcc_bit_depth(b: &[u8]) -> Option<u8> {
    if b.len() < 23 {
        return None;
    }
    let minus8 = b[17] & 0x07;
    if minus8 > 0 || (b[17] & 0xF8) == 0xF8 {
        Some(8 + minus8)
    } else if (b[1] & 0x1F) == 2 {
        Some(10)
    } else {
        Some(8)
    }
}

pub fn parse_hvcc(b: &[u8]) -> Result<Hvc> {
    let bad = || Error::malformed("bad hvcC");
    if b.len() < 23 {
        return Err(bad());
    }
    let profile = b[1] & 0x1F;
    let tier = b[1] & 0x20 != 0;
    let level = b[12];
    let bit_depth = hvcc_bit_depth(b).unwrap_or(8);
    let length_size = (b[21] & 3) as usize + 1;
    let arrays = b[22] as usize;
    let mut p = 23;
    let mut nals = Vec::new();
    for _ in 0..arrays {
        let _kind = *b.get(p).ok_or_else(bad)? & 0x3F;
        let count = u16::from_be_bytes([
            *b.get(p + 1).ok_or_else(bad)?,
            *b.get(p + 2).ok_or_else(bad)?,
        ]) as usize;
        p += 3;
        for _ in 0..count {
            let n = u16::from_be_bytes([*b.get(p).ok_or_else(bad)?, *b.get(p + 1).ok_or_else(bad)?])
                as usize;
            p += 2;
            nals.push(b.get(p..p + n).ok_or_else(bad)?.to_vec());
            p += n;
        }
    }
    Ok(Hvc {
        length_size,
        nals,
        profile,
        tier,
        level,
        bit_depth,
    })
}

/// NAL units joined with start codes, as MediaCodec's csd buffers take them.
pub fn annexb(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::with_capacity(nals.iter().map(|n| n.len() + 4).sum());
    for n in nals {
        v.extend_from_slice(&START);
        v.extend_from_slice(n);
    }
    v
}

/// Rewrites a length-prefixed access unit to start codes. With 4-byte lengths (nearly every
/// file) this is done in place without moving a byte of picture data.
///
/// The lengths are checked before a byte changes. When they don't hold and the packet already
/// starts with a start code (an Annex B stream muxed into Matroska as it was), it is left as
/// it is rather than cut apart by lengths it never had.
pub fn to_annexb(data: &mut Vec<u8>, length_size: usize) -> Result<()> {
    if !lengths_hold(data, length_size) {
        if starts_with_start_code(data) {
            return Ok(());
        }
        return Err(Error::malformed("NAL length runs past the packet"));
    }
    if length_size == 4 {
        let mut p = 0;
        while p + 4 <= data.len() {
            let n = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as usize;
            data[p..p + 4].copy_from_slice(&START);
            // `lengths_hold` checked every step stays inside the packet.
            p += 4 + n;
        }
        return Ok(());
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut p = 0;
    while p + length_size <= data.len() {
        let mut n = 0usize;
        for i in 0..length_size {
            n = (n << 8) | data[p + i] as usize;
        }
        p += length_size;
        out.extend_from_slice(&START);
        out.extend_from_slice(&data[p..p + n]);
        p += n;
    }
    *data = out;
    Ok(())
}

/// True when `length_size`-byte lengths walk the packet without running past its end (a short
/// tail too small for another length is tolerated, as decoders ignore it).
fn lengths_hold(data: &[u8], length_size: usize) -> bool {
    if !(1..=4).contains(&length_size) {
        return false;
    }
    let mut p = 0usize;
    while p + length_size <= data.len() {
        let n = data[p..p + length_size]
            .iter()
            .fold(0usize, |n, &b| (n << 8) | b as usize);
        // Checked: a corrupt length near u32::MAX would wrap `p` on 32-bit and loop forever.
        match p
            .checked_add(length_size)
            .and_then(|x| x.checked_add(n))
            .filter(|&e| e <= data.len())
        {
            Some(e) => p = e,
            None => return false,
        }
    }
    true
}

/// The packet begins with an Annex B start code (`00 00 01` or `00 00 00 01`).
pub fn starts_with_start_code(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&START)
}

/// HDR10 static metadata (SEI 137 mastering display, SEI 144 content light level) from the
/// prefix SEI units of one HEVC access unit, as an IDR carries them in streams whose container
/// says nothing. `length_size` 1..=4: NAL units with lengths of that size, tried first; else (or
/// when they don't hold) start codes. Only the units before the first picture slice are read,
/// so a large keyframe costs no more than its headers.
pub fn hevc_au_sei_hdr(au: &[u8], length_size: usize) -> Option<HdrStatic> {
    // A picture slice (VCL, types 0..=31) ends the headers.
    let is_slice = |h: u8| (h >> 1) & 0x3F <= 31;
    let mut hdr = HdrStatic::default();
    let mut found = false;
    if !au.is_empty() && lengths_hold(au, length_size) {
        let mut p = 0usize;
        while p + length_size <= au.len() {
            let n = au[p..p + length_size]
                .iter()
                .fold(0usize, |n, &b| (n << 8) | b as usize);
            let (s, e) = (p + length_size, p + length_size + n);
            match (s < e).then(|| au[s]) {
                Some(h) if is_slice(h) => break,
                Some(_) => found |= parse_hevc_sei_hdr_into(&au[s..e], &mut hdr),
                None => {}
            }
            p = e;
        }
        return found.then_some(hdr);
    }
    // Start codes: the header byte is looked at before searching on, so the search never runs
    // through a slice.
    let next_start = |from: usize| {
        (from..au.len().saturating_sub(2)).find(|&j| au[j] == 0 && au[j + 1] == 0 && au[j + 2] == 1)
    };
    let mut s = next_start(0)? + 3;
    while let Some(&h) = au.get(s) {
        if is_slice(h) {
            break;
        }
        let next = next_start(s);
        let mut e = next.unwrap_or(au.len());
        while e > s && au[e - 1] == 0 {
            e -= 1;
        }
        found |= parse_hevc_sei_hdr_into(&au[s..e], &mut hdr);
        match next {
            Some(j) => s = j + 3,
            None => break,
        }
    }
    found.then_some(hdr)
}

/// The NAL units of a length-prefixed access unit as (header offset, end), or None when the
/// lengths don't cover the packet exactly (it is something else, start codes perhaps).
pub fn split_length_prefixed(data: &[u8], length_size: usize) -> Option<Vec<(usize, usize)>> {
    if !(1..=4).contains(&length_size) {
        return None;
    }
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        let head = data.get(p..p.checked_add(length_size)?)?;
        let n = head.iter().fold(0usize, |n, &b| (n << 8) | b as usize);
        let s = p + length_size;
        let e = s.checked_add(n).filter(|&e| e <= data.len())?;
        if n == 0 {
            return None;
        }
        out.push((s, e));
        p = e;
    }
    (!out.is_empty()).then_some(out)
}

/// Iterates NAL units of a start-code access unit as (header byte offset, payload).
pub fn split_annexb(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = None;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut end = i;
                while end > s && data[end - 1] == 0 {
                    end -= 1;
                }
                out.push((s, end));
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        out.push((s, data.len()));
    }
    out
}

/// Strips H.264/HEVC emulation prevention bytes (`00 00 03` -> `00 00`).
pub fn rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0u32;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn total_bits(&self) -> usize {
        self.data.len().saturating_mul(8)
    }

    pub fn bit(&mut self) -> Option<u8> {
        if self.pos >= self.total_bits() {
            return None;
        }
        let byte = self.data[self.pos >> 3];
        let shift = 7 - (self.pos & 7);
        self.pos += 1;
        Some((byte >> shift) & 1)
    }

    pub fn bits(&mut self, n: u32) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u32;
        }
        Some(v)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.pos.checked_add(n)?;
        if end > self.total_bits() {
            return None;
        }
        self.pos = end;
        Some(())
    }

    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.bits(zeros)? as u64;
        let val = ((1u64 << zeros) - 1) + suffix;
        u32::try_from(val).ok()
    }

    pub fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as u64;
        if k & 1 != 0 {
            i32::try_from(k.div_ceil(2)).ok()
        } else {
            i32::try_from(-((k / 2) as i64)).ok()
        }
    }
}

/// Parses the colour description prefix shared by H.264 and HEVC `vui_parameters()`.
fn parse_vui_color(r: &mut BitReader) -> Option<Color> {
    // aspect_ratio_info_present_flag
    if r.bit()? != 0 {
        let idc = r.bits(8)?;
        if idc == 255 {
            r.skip(32)?; // sar_width(16) + sar_height(16)
        }
    }
    // overscan_info_present_flag
    if r.bit()? != 0 {
        r.bit()?; // overscan_appropriate_flag
    }
    // video_signal_type_present_flag
    if r.bit()? == 0 {
        return None;
    }
    r.skip(3)?; // video_format
    let full_range = r.bit()? != 0;
    let range = if full_range { 2 } else { 1 };
    let (primaries, transfer, matrix) = if r.bit()? != 0 {
        // colour_description_present_flag
        (r.bits(8)? as u8, r.bits(8)? as u8, r.bits(8)? as u8)
    } else {
        (0, 0, 0)
    };
    Some(Color {
        primaries,
        transfer,
        matrix,
        range,
    })
}

/// ITU-T H.265 7.3.3 `profile_tier_level(1, max_sub_layers_minus1)`.
pub fn skip_hevc_ptl(r: &mut BitReader, max_sub_layers_minus1: usize) -> Option<()> {
    // general_profile_space(2) + general_tier_flag(1) + general_profile_idc(5)
    // + general_profile_compatibility_flag[32](32) + constraint/reserved flags(48)
    // + general_level_idc(8) = 96 bits.
    r.skip(96)?;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub_layers_minus1 {
        sub_profile[i] = r.bit()? != 0;
        sub_level[i] = r.bit()? != 0;
    }
    if max_sub_layers_minus1 > 0 {
        r.skip((8 - max_sub_layers_minus1) * 2)?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile[i] {
            r.skip(88)?;
        }
        if sub_level[i] {
            r.skip(8)?;
        }
    }
    Some(())
}

/// ITU-T H.265 7.3.4 `scaling_list_data()`.
fn skip_hevc_scaling_list(r: &mut BitReader) -> Option<()> {
    for size_id in 0..4u32 {
        let step = if size_id == 3 { 3 } else { 1 };
        for _matrix_id in (0..6).step_by(step) {
            if r.bit()? == 0 {
                // scaling_list_pred_matrix_id_delta
                r.ue()?;
            } else {
                let coef_num = 64usize.min(1usize << (4 + (size_id << 1)));
                if size_id > 1 {
                    // scaling_list_dc_coef_minus8
                    r.se()?;
                }
                for _ in 0..coef_num {
                    // scaling_list_delta_coef
                    r.se()?;
                }
            }
        }
    }
    Some(())
}

struct StRps {
    s0: Vec<i32>,
    s1: Vec<i32>,
}

/// ITU-T H.265 7.3.7 & 7.4.8 `st_ref_pic_set(stRpsIdx)` inside SPS.
fn parse_hevc_st_rps(r: &mut BitReader, st_rps_idx: usize, prev: &[StRps]) -> Option<StRps> {
    let inter = if st_rps_idx != 0 {
        r.bit()? != 0
    } else {
        false
    };
    if inter {
        // Inside SPS, st_rps_idx < num_short_term_ref_pic_sets, so delta_idx_minus1 is absent (0).
        let ref_rps = prev.get(st_rps_idx.checked_sub(1)?)?;
        let delta_rps_sign = r.bit()? as i64;
        let abs_delta_rps_minus1 = r.ue()? as i64;
        let delta_rps = (1 - 2 * delta_rps_sign) * (abs_delta_rps_minus1 + 1);
        let num_delta_pocs = ref_rps.s0.len() + ref_rps.s1.len();
        let mut use_delta = Vec::with_capacity(num_delta_pocs + 1);
        for _ in 0..=num_delta_pocs {
            let used = r.bit()? != 0;
            let ud = if used { true } else { r.bit()? != 0 };
            use_delta.push(ud);
        }
        // Equations (7-59) and (7-61)
        let mut s0 = Vec::new();
        for j in (0..ref_rps.s1.len()).rev() {
            let d_poc = ref_rps.s1[j] as i64 + delta_rps;
            if d_poc < 0 && use_delta[ref_rps.s0.len() + j] {
                s0.push(i32::try_from(d_poc).ok()?);
            }
        }
        if delta_rps < 0 && use_delta[num_delta_pocs] {
            s0.push(i32::try_from(delta_rps).ok()?);
        }
        for j in 0..ref_rps.s0.len() {
            let d_poc = ref_rps.s0[j] as i64 + delta_rps;
            if d_poc < 0 && use_delta[j] {
                s0.push(i32::try_from(d_poc).ok()?);
            }
        }

        let mut s1 = Vec::new();
        for j in (0..ref_rps.s0.len()).rev() {
            let d_poc = ref_rps.s0[j] as i64 + delta_rps;
            if d_poc > 0 && use_delta[j] {
                s1.push(i32::try_from(d_poc).ok()?);
            }
        }
        if delta_rps > 0 && use_delta[num_delta_pocs] {
            s1.push(i32::try_from(delta_rps).ok()?);
        }
        for j in 0..ref_rps.s1.len() {
            let d_poc = ref_rps.s1[j] as i64 + delta_rps;
            if d_poc > 0 && use_delta[ref_rps.s0.len() + j] {
                s1.push(i32::try_from(d_poc).ok()?);
            }
        }
        if s0.len() + s1.len() > 32 {
            return None;
        }
        Some(StRps { s0, s1 })
    } else {
        let num_neg = r.ue()? as usize;
        let num_pos = r.ue()? as usize;
        if num_neg.saturating_add(num_pos) > 32 {
            return None;
        }
        let mut s0 = Vec::with_capacity(num_neg);
        let mut prev_poc = 0i32;
        for _ in 0..num_neg {
            let d = i32::try_from(r.ue()?.checked_add(1)?).ok()?;
            prev_poc = prev_poc.checked_sub(d)?;
            s0.push(prev_poc);
            r.bit()?; // used_by_curr_pic_s0_flag
        }
        let mut s1 = Vec::with_capacity(num_pos);
        prev_poc = 0;
        for _ in 0..num_pos {
            let d = i32::try_from(r.ue()?.checked_add(1)?).ok()?;
            prev_poc = prev_poc.checked_add(d)?;
            s1.push(prev_poc);
            r.bit()?; // used_by_curr_pic_s1_flag
        }
        Some(StRps { s0, s1 })
    }
}

/// Parses VUI colour description from an HEVC SPS NAL unit (NAL type 33).
pub fn hevc_sps_color(nal: &[u8]) -> Option<Color> {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 || ((nal[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    let data = rbsp(&nal[2..]);
    let mut r = BitReader::new(&data);

    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers = r.bits(3)? as usize; // sps_max_sub_layers_minus1
    if max_sub_layers > 6 {
        return None;
    }
    r.bit()?; // sps_temporal_id_nesting_flag
    skip_hevc_ptl(&mut r, max_sub_layers)?;

    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc == 3 {
        r.bit()?; // separate_colour_plane_flag
    }
    r.ue()?; // pic_width_in_luma_samples
    r.ue()?; // pic_height_in_luma_samples
    if r.bit()? != 0 {
        // conformance_window_flag
        for _ in 0..4 {
            r.ue()?;
        }
    }
    r.ue()?; // bit_depth_luma_minus8
    r.ue()?; // bit_depth_chroma_minus8
    let log2_max_poc_lsb_minus4 = r.ue()?;
    if log2_max_poc_lsb_minus4 > 12 {
        return None;
    }

    let sub_layer_ordering = r.bit()? != 0;
    let start = if sub_layer_ordering {
        0
    } else {
        max_sub_layers
    };
    for _ in start..=max_sub_layers {
        r.ue()?; // sps_max_dec_pic_buffering_minus1
        r.ue()?; // sps_max_num_reorder_pics
        r.ue()?; // sps_max_latency_increase_plus1
    }

    for _ in 0..6 {
        r.ue()?;
    }

    if r.bit()? != 0 {
        // scaling_list_enabled_flag
        if r.bit()? != 0 {
            // sps_scaling_list_data_present_flag
            skip_hevc_scaling_list(&mut r)?;
        }
    }
    r.bit()?; // amp_enabled_flag
    r.bit()?; // sample_adaptive_offset_enabled_flag
    if r.bit()? != 0 {
        // pcm_enabled_flag
        r.skip(8)?; // pcm_sample_bit_depth_luma_minus1(4) + chroma_minus1(4)
        r.ue()?; // log2_min_pcm_luma_coding_block_size_minus3
        r.ue()?; // log2_diff_max_min_pcm_luma_coding_block_size
        r.bit()?; // pcm_loop_filter_disabled_flag
    }

    let num_st_rps = r.ue()? as usize;
    if num_st_rps > 64 {
        return None;
    }
    let mut rps = Vec::with_capacity(num_st_rps);
    for i in 0..num_st_rps {
        rps.push(parse_hevc_st_rps(&mut r, i, &rps)?);
    }

    if r.bit()? != 0 {
        // long_term_ref_pics_present_flag
        let num_lt = r.ue()? as usize;
        if num_lt > 64 {
            return None;
        }
        let poc_bits = log2_max_poc_lsb_minus4 as usize + 4;
        for _ in 0..num_lt {
            r.skip(poc_bits + 1)?; // lt_ref_pic_poc_lsb_sps + used_by_curr_pic_lt_sps_flag
        }
    }

    r.bit()?; // sps_temporal_mvp_enabled_flag
    r.bit()?; // strong_intra_smoothing_enabled_flag
    if r.bit()? == 0 {
        // vui_parameters_present_flag
        return None;
    }
    parse_vui_color(&mut r)
}

fn parse_hevc_sei_hdr_into(nal: &[u8], hdr: &mut HdrStatic) -> bool {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 || ((nal[0] >> 1) & 0x3F) != 39 {
        return false;
    }
    let data = rbsp(&nal[2..]);
    let mut p = 0usize;
    let mut found = false;
    while p < data.len() {
        // rbsp_trailing_bits: 0x80 followed only by trailing zero bytes.
        if data[p] == 0x80 && data[p + 1..].iter().all(|&b| b == 0) {
            break;
        }
        let mut payload_type = 0usize;
        while p < data.len() && data[p] == 0xFF {
            payload_type = payload_type.saturating_add(255);
            p += 1;
        }
        if p >= data.len() {
            break;
        }
        payload_type = payload_type.saturating_add(data[p] as usize);
        p += 1;

        let mut payload_size = 0usize;
        while p < data.len() && data[p] == 0xFF {
            payload_size = payload_size.saturating_add(255);
            p += 1;
        }
        if p >= data.len() {
            break;
        }
        payload_size = payload_size.saturating_add(data[p] as usize);
        p += 1;

        let Some(end) = p.checked_add(payload_size) else {
            break;
        };
        let Some(payload) = data.get(p..end) else {
            break;
        };
        p = end;

        match payload_type {
            // Mastering Display Colour Volume (H.265 D.2.28 / SMPTE ST 2086):
            // G(x,y), B(x,y), R(x,y), White(x,y) as u16 / 50000; max/min lum as u32 / 10000.
            137 if payload.len() >= 24 => {
                let u16_at = |i: usize| u16::from_be_bytes([payload[i], payload[i + 1]]);
                let u32_at = |i: usize| {
                    u32::from_be_bytes([payload[i], payload[i + 1], payload[i + 2], payload[i + 3]])
                };
                let xy = |i: usize| (u16_at(i) as f32 / 50_000.0, u16_at(i + 2) as f32 / 50_000.0);
                let g = xy(0);
                let b = xy(4);
                let r = xy(8);
                let w = xy(12);
                hdr.primaries = [r, g, b];
                hdr.white = w;
                hdr.max_luminance = u32_at(16) as f32 / 10_000.0;
                hdr.min_luminance = u32_at(20) as f32 / 10_000.0;
                found = true;
            }
            // Content Light Level Info (H.265 D.2.35): max_cll u16, max_fall u16.
            144 if payload.len() >= 4 => {
                hdr.max_cll = u16::from_be_bytes([payload[0], payload[1]]);
                hdr.max_fall = u16::from_be_bytes([payload[2], payload[3]]);
                found = true;
            }
            _ => {}
        }
    }
    found
}

/// Parses HDR10 static metadata (SEI 137 Mastering Display, SEI 144 CLL) from an HEVC prefix SEI NAL unit.
pub fn hevc_sei_hdr(nal: &[u8]) -> Option<HdrStatic> {
    let mut hdr = HdrStatic::default();
    parse_hevc_sei_hdr_into(nal, &mut hdr).then_some(hdr)
}

/// Extracts VUI colour metadata and prefix SEI HDR10 static metadata from an hvcC record.
pub fn hvcc_color_and_hdr(b: &[u8]) -> (Option<Color>, Option<HdrStatic>) {
    let Ok(h) = parse_hvcc(b) else {
        return (None, None);
    };
    let mut color = None;
    let mut hdr = HdrStatic::default();
    let mut has_hdr = false;
    for nal in &h.nals {
        if nal.len() < 2 || (nal[0] & 0x80) != 0 {
            continue;
        }
        match (nal[0] >> 1) & 0x3F {
            33 if color.is_none() => color = hevc_sps_color(nal),
            39 if parse_hevc_sei_hdr_into(nal, &mut hdr) => has_hdr = true,
            _ => {}
        }
    }
    (color, has_hdr.then_some(hdr))
}

/// ITU-T H.264 7.3.2.1.1.1 `scaling_list()`.
fn skip_h264_scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.se()?;
            next_scale = (last_scale + delta).rem_euclid(256);
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

/// Parses VUI colour description from an H.264 SPS NAL unit (NAL type 7).
pub fn h264_sps_color(nal: &[u8]) -> Option<Color> {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    let data = rbsp(&nal[1..]);
    let mut r = BitReader::new(&data);

    let profile_idc = r.bits(8)?;
    r.skip(16)?; // constraint flags + level_idc
    r.ue()?; // seq_parameter_set_id

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bit()?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? != 0 {
            // seq_scaling_matrix_present_flag
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.bit()? != 0 {
                    skip_h264_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        // pic_order_cnt_type
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.bit()?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            let n = r.ue()? as usize;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                r.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    r.ue()?; // pic_width_in_mbs_minus1
    r.ue()?; // pic_height_in_map_units_minus1
    if r.bit()? == 0 {
        // frame_mbs_only_flag
        r.bit()?; // mb_adaptive_frame_field_flag
    }
    r.bit()?; // direct_8x8_inference_flag
    if r.bit()? != 0 {
        // frame_cropping_flag
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if r.bit()? == 0 {
        // vui_parameters_present_flag
        return None;
    }
    parse_vui_color(&mut r)
}

/// Extracts VUI colour metadata from an avcC record's SPS NAL units.
pub fn avcc_color(b: &[u8]) -> Option<Color> {
    let a = parse_avcc(b).ok()?;
    a.sps.iter().find_map(|sps| h264_sps_color(sps))
}

/// Fills unset (`0` or ITU-T H.273 unspecified `2`) colour fields of `dst` from `src`.
/// For `range`, `1` = limited and `2` = full, so only `0` is treated as unset.
pub fn merge_color(dst: &mut Color, src: Color) {
    let fill_h273 = |d: &mut u8, s: u8| {
        if (*d == 0 || *d == 2) && s != 0 && s != 2 {
            *d = s;
        }
    };
    fill_h273(&mut dst.primaries, src.primaries);
    fill_h273(&mut dst.transfer, src.transfer);
    fill_h273(&mut dst.matrix, src.matrix);
    if dst.range == 0 && src.range != 0 {
        dst.range = src.range;
    }
}

/// Fills missing HDR static metadata from `src`, keeping any values already set on `dst`.
pub fn merge_hdr(dst: &mut Option<HdrStatic>, src: Option<HdrStatic>) {
    let Some(s) = src else {
        return;
    };
    match dst {
        None => *dst = Some(s),
        Some(d) => {
            if d.max_luminance == 0.0 && s.max_luminance > 0.0 {
                d.primaries = s.primaries;
                d.white = s.white;
                d.max_luminance = s.max_luminance;
                d.min_luminance = s.min_luminance;
            }
            if d.max_cll == 0 && d.max_fall == 0 && (s.max_cll > 0 || s.max_fall > 0) {
                d.max_cll = s.max_cll;
                d.max_fall = s.max_fall;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_epb(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(rbsp.len() + 4);
        let mut zeros = 0u32;
        for &b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        out
    }

    fn build_sei_nal(messages: &[(usize, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (mut ty, payload) in messages.iter().cloned() {
            while ty >= 255 {
                body.push(0xFF);
                ty -= 255;
            }
            body.push(ty as u8);
            let mut sz = payload.len();
            while sz >= 255 {
                body.push(0xFF);
                sz -= 255;
            }
            body.push(sz as u8);
            body.extend_from_slice(&payload);
        }
        body.push(0x80);
        let mut nal = vec![39 << 1, 1];
        nal.extend_from_slice(&add_epb(&body));
        nal
    }

    #[test]
    fn to_annexb_handles_length_prefixes_annexb_passthrough_and_bad_lengths() {
        let mut d = vec![0, 0, 0, 2, 0x40, 1, 0, 0, 0, 1, 0x42];
        to_annexb(&mut d, 4).unwrap();
        assert_eq!(d, vec![0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42]);
        assert_eq!(split_annexb(&d), vec![(4, 6), (10, 11)]);

        // Annex B packets already using start codes pass unchanged.
        let au = vec![
            0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01, 0, 0, 1, 0x26, 0x01, 0xaf,
        ];
        let mut pass = au.clone();
        to_annexb(&mut pass, 4).unwrap();
        assert_eq!(pass, au);

        // Lying lengths fail without mutating input.
        let mut bad = vec![0, 0, 0, 2, 0x40, 1, 0, 0, 0, 9, 0x42];
        let before = bad.clone();
        assert!(to_annexb(&mut bad, 4).is_err());
        assert_eq!(bad, before);
    }

    #[test]
    fn hevc_sei_hdr_and_bit_depth_extraction() {
        let mut mdcv = Vec::new();
        for v in [
            8_500u16, 39_850, 6_550, 2_300, 35_400, 14_600, 15_635, 16_450,
        ] {
            mdcv.extend_from_slice(&v.to_be_bytes());
        }
        mdcv.extend_from_slice(&40_000_000u32.to_be_bytes());
        mdcv.extend_from_slice(&50u32.to_be_bytes());
        let sei = build_sei_nal(&[(137, mdcv), (144, vec![0x03, 0xE8, 0x01, 0x90])]);
        let idr = vec![19 << 1, 1, 0xaf, 0x00, 0x00, 0x03, 0x01];
        let mut lp = Vec::new();
        for u in [&sei, &idr] {
            lp.extend_from_slice(&(u.len() as u32).to_be_bytes());
            lp.extend_from_slice(u);
        }
        let hdr = hevc_au_sei_hdr(&lp, 4).expect("HDR SEI");
        assert_eq!((hdr.max_luminance, hdr.min_luminance), (4000.0, 0.005));
        assert_eq!((hdr.max_cll, hdr.max_fall), (1000, 400));

        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[1] = 2; // Main 10
        hvcc[17] = 0xFA;
        hvcc[21] = 0x0F;
        assert_eq!(hvcc_bit_depth(&hvcc), Some(10));
        hvcc[17] = 0xF8;
        assert_eq!(hvcc_bit_depth(&hvcc), Some(8));
    }

    #[test]
    fn merge_color_and_hdr_preserve_explicit_container_values() {
        let mut c = Color {
            primaries: 2,
            transfer: 1,
            matrix: 0,
            range: 2,
        };
        merge_color(
            &mut c,
            Color {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                range: 1,
            },
        );
        assert_eq!(
            c,
            Color {
                primaries: 9,
                transfer: 1,
                matrix: 9,
                range: 2
            }
        );

        let mut hdr = Some(HdrStatic {
            max_cll: 500,
            max_fall: 200,
            ..Default::default()
        });
        merge_hdr(
            &mut hdr,
            Some(HdrStatic {
                max_luminance: 1000.0,
                max_cll: 1000,
                max_fall: 400,
                ..Default::default()
            }),
        );
        let h = hdr.unwrap();
        assert_eq!((h.max_cll, h.max_fall, h.max_luminance), (500, 200, 1000.0));
    }
}
