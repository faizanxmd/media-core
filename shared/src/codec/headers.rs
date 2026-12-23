//! What a picture stream's own headers say about it: colours, brightness and bit depth.
//!
//! Files often leave these out of the container, so `fill_in` looks for them here. Only as
//! much of a header is read as it takes to reach them; the names in the comments are the
//! ones the H.264 and HEVC standards use.

use super::bits::{unescape, BitReader};
use super::nal;
use crate::media::{Codec, Color, HdrStatic, VideoParams};

/// Fills in what the container left out about a track's picture from the track's setup bytes.
/// What the container does say stays.
pub fn fill_in(v: &mut VideoParams, codec: &Codec, private: &[u8]) {
    match codec {
        Codec::Hevc => {
            let Ok(h) = nal::parse_hvcc(private) else {
                return;
            };
            if let Some(c) = h.nals.iter().find_map(|n| hevc_sps(n)?.color) {
                merge_color(&mut v.color, c);
            }
            let mut hdr = HdrStatic::default();
            let found = h.nals.iter().filter(|n| read_sei(n, &mut hdr)).count();
            if found > 0 {
                merge_hdr(&mut v.hdr, hdr);
            }
        }
        Codec::H264 => {
            let Ok(a) = nal::parse_avcc(private) else {
                return;
            };
            if let Some(c) = a.sps.iter().find_map(|sps| h264_sps_color(sps)) {
                merge_color(&mut v.color, c);
            }
        }
        _ => {}
    }
}

/// HDR10 metadata from the headers of one HEVC picture with start codes, where a keyframe
/// carries it when the container says nothing. Reading stops at the picture itself, so a large
/// keyframe costs no more than its headers.
pub fn hevc_picture_hdr(au: &[u8]) -> Option<HdrStatic> {
    let mut hdr = HdrStatic::default();
    let mut found = false;
    // The header byte is looked at before searching on, so the search never runs through a
    // picture.
    let next_start =
        |from: usize| (from..au.len().saturating_sub(2)).find(|&j| au[j..].starts_with(&[0, 0, 1]));
    let mut s = next_start(0)? + 3;
    while let Some(&h) = au.get(s) {
        // Unit types up to 31 are pictures.
        if nal::hevc_type(h) <= 31 {
            break;
        }
        let next = next_start(s);
        let mut e = next.unwrap_or(au.len());
        while e > s && au[e - 1] == 0 {
            e -= 1;
        }
        found |= read_sei(&au[s..e], &mut hdr);
        match next {
            Some(j) => s = j + 3,
            None => break,
        }
    }
    found.then_some(hdr)
}

/// The colour part of `vui_parameters()`, the same in H.264 and HEVC.
fn vui_color(r: &mut BitReader) -> Option<Color> {
    // aspect_ratio_info_present_flag
    if r.bit()? {
        let idc = r.bits(8)?;
        if idc == 255 {
            r.skip(32)?; // sar_width(16) + sar_height(16)
        }
    }
    // overscan_info_present_flag
    if r.bit()? {
        r.bit()?; // overscan_appropriate_flag
    }
    // video_signal_type_present_flag
    if !r.bit()? {
        return None;
    }
    r.skip(3)?; // video_format
    let full_range = r.bit()?;
    let range = if full_range { 2 } else { 1 };
    let (primaries, transfer, matrix) = if r.bit()? {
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
fn skip_hevc_ptl(r: &mut BitReader, max_sub_layers_minus1: usize) -> Option<()> {
    r.skip(96)?; // the general profile, tier and level
    let mut present = 0;
    for _ in 0..max_sub_layers_minus1 {
        present += if r.bit()? { 88 } else { 0 }; // sub_layer_profile_present_flag
        present += if r.bit()? { 8 } else { 0 }; // sub_layer_level_present_flag
    }
    if max_sub_layers_minus1 > 0 {
        r.skip((8 - max_sub_layers_minus1) * 2)?;
    }
    r.skip(present)
}

/// ITU-T H.265 7.3.4 `scaling_list_data()`.
fn skip_hevc_scaling_list(r: &mut BitReader) -> Option<()> {
    for size_id in 0..4 {
        let step = if size_id == 3 { 3 } else { 1 };
        for _matrix_id in (0..6).step_by(step) {
            if !r.bit()? {
                // scaling_list_pred_matrix_id_delta
                r.ue()?;
            } else {
                let coef_num = 64.min(1 << (4 + (size_id << 1)));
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
    if st_rps_idx != 0 && r.bit()? {
        // Inside SPS, st_rps_idx < num_short_term_ref_pic_sets, so delta_idx_minus1 is absent (0).
        let ref_rps = prev.get(st_rps_idx.checked_sub(1)?)?;
        let negative = r.bit()?;
        let size = r.ue()? as i64 + 1; // abs_delta_rps_minus1
        let delta_rps = if negative { -size } else { size };
        let num_delta_pocs = ref_rps.s0.len() + ref_rps.s1.len();
        let mut use_delta = Vec::with_capacity(num_delta_pocs + 1);
        for _ in 0..=num_delta_pocs {
            let used = r.bit()?;
            use_delta.push(used || r.bit()?);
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
        let (num_neg, num_pos) = (r.ue()?, r.ue()?);
        if num_neg + num_pos > 32 {
            return None;
        }
        let mut s0 = Vec::new();
        let mut prev_poc = 0i32;
        for _ in 0..num_neg {
            let d = i32::try_from(r.ue()? + 1).ok()?;
            prev_poc = prev_poc.checked_sub(d)?;
            s0.push(prev_poc);
            r.bit()?; // used_by_curr_pic_s0_flag
        }
        let mut s1 = Vec::new();
        prev_poc = 0;
        for _ in 0..num_pos {
            let d = i32::try_from(r.ue()? + 1).ok()?;
            prev_poc = prev_poc.checked_add(d)?;
            s1.push(prev_poc);
            r.bit()?; // used_by_curr_pic_s1_flag
        }
        Some(StRps { s0, s1 })
    }
}

/// What an HEVC sequence header (SPS) says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HevcSps {
    pub id: u64,
    /// The deeper of brightness and colour. None when the header ends before it.
    pub bit_depth: Option<u8>,
    pub color: Option<Color>,
}

/// Reads an HEVC SPS NAL unit (type 33); None when it isn't one.
pub fn hevc_sps(nal: &[u8]) -> Option<HevcSps> {
    if nal.len() < 3 || nal[0] >> 7 != 0 || nal::hevc_type(nal[0]) != 33 {
        return None;
    }
    let data = unescape(&nal[2..]);
    let mut r = BitReader::new(&data);

    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers = r.bits(3)? as usize; // sps_max_sub_layers_minus1
    if max_sub_layers > 6 {
        return None;
    }
    r.bit()?; // sps_temporal_id_nesting_flag
    skip_hevc_ptl(&mut r, max_sub_layers)?;
    let mut sps = HevcSps {
        id: r.ue()?,
        ..HevcSps::default()
    };
    // A header cut short still says what came before the cut.
    let _ = hevc_sps_rest(&mut r, max_sub_layers, &mut sps);
    Some(sps)
}

/// The SPS after its id, as far as the colours.
fn hevc_sps_rest(r: &mut BitReader, max_sub_layers: usize, sps: &mut HevcSps) -> Option<()> {
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc == 3 {
        r.bit()?; // separate_colour_plane_flag
    }
    r.ue()?; // pic_width_in_luma_samples
    r.ue()?; // pic_height_in_luma_samples
    if r.bit()? {
        // conformance_window_flag
        for _ in 0..4 {
            r.ue()?;
        }
    }
    let (luma, chroma) = (r.ue()?, r.ue()?); // bit_depth_…_minus8
    sps.bit_depth = Some(8 + luma.max(chroma).min(8) as u8);
    let log2_max_poc_lsb_minus4 = r.ue()?;
    if log2_max_poc_lsb_minus4 > 12 {
        return None;
    }

    let sub_layer_ordering = r.bit()?;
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

    if r.bit()? {
        // scaling_list_enabled_flag
        if r.bit()? {
            // sps_scaling_list_data_present_flag
            skip_hevc_scaling_list(r)?;
        }
    }
    r.bit()?; // amp_enabled_flag
    r.bit()?; // sample_adaptive_offset_enabled_flag
    if r.bit()? {
        // pcm_enabled_flag
        r.skip(8)?; // pcm_sample_bit_depth_luma_minus1(4) + chroma_minus1(4)
        r.ue()?; // log2_min_pcm_luma_coding_block_size_minus3
        r.ue()?; // log2_diff_max_min_pcm_luma_coding_block_size
        r.bit()?; // pcm_loop_filter_disabled_flag
    }

    let num_st_rps = r.ue()?;
    if num_st_rps > 64 {
        return None;
    }
    let mut rps = Vec::new();
    for i in 0..num_st_rps as usize {
        rps.push(parse_hevc_st_rps(r, i, &rps)?);
    }

    if r.bit()? {
        // long_term_ref_pics_present_flag
        let num_lt = r.ue()?;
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
    if r.bit()? {
        // vui_parameters_present_flag
        sps.color = vui_color(r);
    }
    Some(())
}

/// Adds the HDR10 metadata in an HEVC prefix SEI NAL unit (type 39) to `hdr`: the screen the
/// film was mastered on (137) and its light levels (144). False when it holds neither.
fn read_sei(nal: &[u8], hdr: &mut HdrStatic) -> bool {
    if nal.len() < 2 || nal[0] >> 7 != 0 || nal::hevc_type(nal[0]) != 39 {
        return false;
    }
    let data = unescape(&nal[2..]);
    let mut rest = &data[..];
    let mut found = false;
    // Each message: its type, its size, then that many bytes. A lone 0x80 ends the unit.
    while rest.first().is_some_and(|&b| b != 0x80) || rest.iter().skip(1).any(|&b| b != 0) {
        let Some(kind) = sei_number(&mut rest) else {
            break;
        };
        let Some(size) = sei_number(&mut rest).filter(|&n| n <= rest.len()) else {
            break;
        };
        let payload;
        (payload, rest) = rest.split_at(size);
        match kind {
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

/// A type or size in an SEI: 255 for every whole 255 in it, then what is left.
fn sei_number(rest: &mut &[u8]) -> Option<usize> {
    let mut n = 0;
    loop {
        let (&b, tail) = rest.split_first()?;
        *rest = tail;
        n += b as usize;
        if b != 255 {
            return Some(n);
        }
    }
}

/// ITU-T H.264 7.3.2.1.1.1 `scaling_list()`.
fn skip_h264_scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let (mut last_scale, mut next_scale) = (8, 8);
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

/// The colours an H.264 SPS NAL unit (type 7) says.
fn h264_sps_color(nal: &[u8]) -> Option<Color> {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    let data = unescape(&nal[1..]);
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
        if r.bit()? {
            // seq_scaling_matrix_present_flag
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.bit()? {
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
            let n = r.ue()?;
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
    if !r.bit()? {
        // frame_mbs_only_flag
        r.bit()?; // mb_adaptive_frame_field_flag
    }
    r.bit()?; // direct_8x8_inference_flag
    if r.bit()? {
        // frame_cropping_flag
        for _ in 0..4 {
            r.ue()?;
        }
    }
    if !r.bit()? {
        // vui_parameters_present_flag
        return None;
    }
    vui_color(&mut r)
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

/// Fills what `dst` doesn't say from `src`.
fn merge_hdr(dst: &mut Option<HdrStatic>, src: HdrStatic) {
    let d = dst.get_or_insert(src);
    if d.max_luminance == 0.0 && src.max_luminance > 0.0 {
        d.primaries = src.primaries;
        d.white = src.white;
        d.max_luminance = src.max_luminance;
        d.min_luminance = src.min_luminance;
    }
    if d.max_cll == 0 && d.max_fall == 0 {
        d.max_cll = src.max_cll;
        d.max_fall = src.max_fall;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::bits::{escape, BitWriter};
    use super::*;

    fn build_hevc_sps_complex(vui: Option<Color>) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(4, 0); // sps_video_parameter_set_id
        w.bits(3, 2); // sps_max_sub_layers_minus1 = 2
        w.bit(true); // sps_temporal_id_nesting_flag

        // profile_tier_level(1, 2)
        w.bits(2, 0); // general_profile_space
        w.bit(true); // general_tier_flag
        w.bits(5, 2); // general_profile_idc = Main 10
        w.bits(32, 0x2000_0000); // general_profile_compatibility_flag
        w.bits(32, 0xB000_0000); // constraint flags high 32
        w.bits(16, 0x0000_0000); // constraint flags low 16 (triggers 0x00 0x00 0x03 EPB!)
        w.bits(8, 153); // general_level_idc
                        // sub_layer_profile_present_flag / level_present_flag for i = 0, 1
        w.bit(true);
        w.bit(false); // i = 0: profile only
        w.bit(false);
        w.bit(true); // i = 1: level only
        w.bits((8 - 2) * 2, 0); // reserved_zero_2bits
                                // sub-layer 0 profile (88 bits)
        w.bits(32, 0);
        w.bits(32, 0);
        w.bits(24, 0);
        // sub-layer 1 level (8 bits)
        w.bits(8, 120);

        w.ue(0); // sps_seq_parameter_set_id
        w.ue(1); // chroma_format_idc = 4:2:0
        w.ue(3840); // pic_width_in_luma_samples
        w.ue(2160); // pic_height_in_luma_samples
        w.bit(true); // conformance_window_flag
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4);
        w.ue(2); // bit_depth_luma_minus8 = 2 (10-bit)
        w.ue(2); // bit_depth_chroma_minus8 = 2
        w.ue(4); // log2_max_pic_order_cnt_lsb_minus4 = 4 (8-bit POC)

        w.bit(true); // sps_sub_layer_ordering_info_present_flag
        for _ in 0..=2 {
            w.ue(4);
            w.ue(2);
            w.ue(0);
        }

        // 6 coding/transform block size fields
        for v in [0, 3, 0, 3, 2, 2] {
            w.ue(v);
        }

        // scaling_list_enabled_flag = 1, sps_scaling_list_data_present_flag = 1
        w.bit(true);
        w.bit(true);
        for size_id in 0..4u32 {
            let step = if size_id == 3 { 3 } else { 1 };
            for matrix_id in (0..6).step_by(step) {
                if matrix_id == 0 {
                    w.bit(true); // explicit coefs
                    let coef_num = 64usize.min(1usize << (4 + (size_id << 1)));
                    if size_id > 1 {
                        w.se(8); // dc_coef_minus8
                    }
                    for _ in 0..coef_num {
                        w.se(0); // delta_coef
                    }
                } else {
                    w.bit(false); // pred mode
                    w.ue(0); // pred_matrix_id_delta
                }
            }
        }

        w.bit(true); // amp_enabled_flag
        w.bit(true); // sample_adaptive_offset_enabled_flag
        w.bit(true); // pcm_enabled_flag
        w.bits(4, 9); // pcm_sample_bit_depth_luma_minus1
        w.bits(4, 9); // pcm_sample_bit_depth_chroma_minus1
        w.ue(0);
        w.ue(2);
        w.bit(false);

        // 4 short-term reference picture sets exercising inter prediction & dPoc == 0 exclusion:
        // Set 0 (explicit): s0 = [-2, -4], s1 = [2] (num_delta_pocs = 3)
        w.ue(4);
        w.ue(2); // num_negative_pics
        w.ue(1); // num_positive_pics
        w.ue(1);
        w.bit(true); // -2
        w.ue(1);
        w.bit(true); // -4
        w.ue(1);
        w.bit(true); // +2

        // Set 1 (inter from Set 0): delta_rps = -1 (sign=1, abs_minus1=0)
        // Ref POCs: [-2, -4, +2, 0] -> + delta_rps(-1) = [-3, -5, +1, -1]
        // Keep indices 0 (used=1), 1 (used=0, use_delta=0 -> dropped), 2 (used=1), 3 (used=0, use_delta=1)
        // Resulting: s0 = [-1, -3], s1 = [+1] (num_delta_pocs = 3)
        w.bit(true); // inter_ref_pic_set_prediction_flag
        w.bit(true); // delta_rps_sign = 1 (-)
        w.ue(0); // abs_delta_rps_minus1 = 0 -> delta_rps = -1
        w.bit(true); // j=0: used=1
        w.bit(false);
        w.bit(false); // j=1: used=0, use_delta=0 (dropped)
        w.bit(true); // j=2: used=1
        w.bit(false);
        w.bit(true); // j=3: used=0, use_delta=1

        // Set 2 (inter from Set 1): delta_rps = +1 (sign=0, abs_minus1=0)
        // Ref POCs: s0=[-1, -3], s1=[+1], cur=0 -> + delta_rps(+1) = [0, -2, +2, +1]
        // Note j=0 gives dPoc = -1 + 1 = 0, excluded from both s0 and s1 even with use_delta=1!
        // Resulting: s0 = [-2], s1 = [+1, +2] (num_delta_pocs = 3, NOT 4!)
        w.bit(true); // inter
        w.bit(false); // delta_rps_sign = 0 (+)
        w.ue(0); // delta_rps = +1
        for _ in 0..=3 {
            w.bit(true); // all used=1
        }

        // Set 3 (inter from Set 2): reads num_delta_pocs[2] + 1 = 4 flags
        w.bit(true); // inter
        w.bit(true); // delta_rps = -1
        w.ue(0);
        for _ in 0..=3 {
            w.bit(true);
        }

        // long_term_ref_pics_present_flag = 1, 2 entries (poc_bits = 4 + 4 = 8)
        w.bit(true);
        w.ue(2);
        w.bits(8, 10);
        w.bit(true);
        w.bits(8, 20);
        w.bit(false);

        w.bit(true); // sps_temporal_mvp_enabled_flag
        w.bit(true); // strong_intra_smoothing_enabled_flag

        if let Some(c) = vui {
            w.bit(true); // vui_parameters_present_flag
            w.bit(true); // aspect_ratio_info_present_flag
            w.bits(8, 255); // EXTENDED_SAR
            w.bits(16, 1); // sar_width
            w.bits(16, 1); // sar_height
            w.bit(true); // overscan_info_present_flag
            w.bit(false); // overscan_appropriate_flag
            w.bit(true); // video_signal_type_present_flag
            w.bits(3, 5); // video_format = unspecified
            w.bit(c.range == 2); // video_full_range_flag
            w.bit(true); // colour_description_present_flag
            w.bits(8, c.primaries as u64);
            w.bits(8, c.transfer as u64);
            w.bits(8, c.matrix as u64);
        } else {
            w.bit(false); // vui_parameters_present_flag = 0
        }

        let mut nal = vec![33 << 1, 1]; // HEVC SPS NAL header (type 33, nuh_temporal_id_plus1 = 1)
        nal.extend_from_slice(&escape(&w.finish()));
        nal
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
        body.push(0x80); // rbsp_trailing_bits
        let mut nal = vec![39 << 1, 1]; // PREFIX_SEI_NUT (type 39)
        nal.extend_from_slice(&escape(&body));
        nal
    }

    fn build_hvcc(profile: u8, bit_depth_byte: u8, nals: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0u8; 23];
        b[0] = 1;
        b[1] = profile & 0x1F;
        b[12] = 153;
        b[16] = 0xFD; // chromaFormat = 4:2:0
        b[17] = bit_depth_byte;
        b[18] = bit_depth_byte;
        b[21] = 0x0F; // length_size = 4
        b[22] = nals.len() as u8;
        for (kind, nal) in nals {
            b.push(0x80 | (*kind & 0x3F));
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            b.extend_from_slice(nal);
        }
        b
    }

    fn build_h264_sps(profile_idc: u8, poc_type: u32, with_scaling: bool, vui: Color) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(8, profile_idc as u64);
        w.bits(8, 0); // constraint flags
        w.bits(8, 51); // level_idc
        w.ue(0); // seq_parameter_set_id

        if matches!(profile_idc, 100 | 110 | 122 | 244) {
            w.ue(1); // chroma_format_idc = 4:2:0
            w.ue(if profile_idc == 110 { 2 } else { 0 }); // bit_depth_luma_minus8
            w.ue(if profile_idc == 110 { 2 } else { 0 }); // bit_depth_chroma_minus8
            w.bit(false); // qpprime_y_zero_transform_bypass_flag
            if with_scaling {
                w.bit(true); // seq_scaling_matrix_present_flag
                for i in 0..8 {
                    if i == 0 {
                        w.bit(true);
                        // First delta = -8 -> nextScale = (8 - 8) % 256 = 0 -> stops early!
                        w.se(-8);
                    } else if i == 6 {
                        w.bit(true);
                        for _ in 0..64 {
                            w.se(0); // nextScale stays 8
                        }
                    } else {
                        w.bit(false);
                    }
                }
            } else {
                w.bit(false);
            }
        }

        w.ue(4); // log2_max_frame_num_minus4
        w.ue(poc_type.into());
        match poc_type {
            0 => w.ue(4),
            1 => {
                w.bit(false);
                w.se(-1);
                w.se(1);
                w.ue(2);
                w.se(2);
                w.se(-2);
            }
            _ => {}
        }
        w.ue(4); // max_num_ref_frames
        w.bit(false); // gaps_in_frame_num_value_allowed_flag
        w.ue(119); // width in mbs - 1 (1920)
        w.ue(67); // height in map units - 1 (1088)
        w.bit(true); // frame_mbs_only_flag
        w.bit(true); // direct_8x8_inference_flag
        w.bit(true); // frame_cropping_flag
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4);
        // VUI
        w.bit(true); // vui_parameters_present_flag
        w.bit(true); // aspect_ratio_info_present_flag
        w.bits(8, 1); // 1:1
        w.bit(false); // overscan_info_present_flag
        w.bit(true); // video_signal_type_present_flag
        w.bits(3, 5); // video_format
        w.bit(vui.range == 2);
        w.bit(true); // colour_description_present_flag
        w.bits(8, vui.primaries as u64);
        w.bits(8, vui.transfer as u64);
        w.bits(8, vui.matrix as u64);

        let mut nal = vec![0x67]; // H.264 SPS (nal_ref_idc=3, nal_unit_type=7)
        nal.extend_from_slice(&escape(&w.finish()));
        nal
    }

    fn hdr10_sei() -> Vec<u8> {
        let mut mdcv = Vec::new();
        for v in [
            8_500u16, 39_850, // G (0.17, 0.797)
            6_550, 2_300, // B (0.131, 0.046)
            35_400, 14_600, // R (0.708, 0.292)
            15_635, 16_450, // White
        ] {
            mdcv.extend_from_slice(&v.to_be_bytes());
        }
        mdcv.extend_from_slice(&40_000_000u32.to_be_bytes()); // 4000 cd/m²
        mdcv.extend_from_slice(&50u32.to_be_bytes()); // 0.005 cd/m²
        let mut clli = Vec::new();
        clli.extend_from_slice(&1_600u16.to_be_bytes());
        clli.extend_from_slice(&350u16.to_be_bytes());
        build_sei_nal(&[(137, mdcv), (144, clli)])
    }

    fn check_hdr10(hdr: HdrStatic) {
        assert_eq!(hdr.primaries[0], (0.708, 0.292));
        assert_eq!(hdr.primaries[1], (0.17, 0.797));
        assert_eq!(hdr.white, (0.3127, 0.329));
        assert_eq!((hdr.max_luminance, hdr.min_luminance), (4000.0, 0.005));
        assert_eq!((hdr.max_cll, hdr.max_fall), (1600, 350));
    }

    #[test]
    fn idr_prefix_sei_gives_hdr10_metadata() {
        let aud = vec![35 << 1, 1, 0x50];
        let vps = vec![32 << 1, 1, 0x0c, 0x01];
        let sei = hdr10_sei();
        // IDR_W_RADL slice, then a prefix SEI after it that must not be read (it says 1 nit).
        let idr = vec![19 << 1, 1, 0xaf, 0x00, 0x00, 0x03, 0x01, 0x10];
        let mut late = Vec::new();
        late.extend_from_slice(&1u16.to_be_bytes());
        late.extend_from_slice(&1u16.to_be_bytes());
        let late_sei = build_sei_nal(&[(144, late)]);
        let units = [&aud, &vps, &sei, &idr, &late_sei];

        let mut ab = Vec::new();
        for u in units {
            ab.extend_from_slice(&[0, 0, 0, 1]);
            ab.extend_from_slice(u);
        }
        check_hdr10(hevc_picture_hdr(&ab).expect("SEI with start codes"));

        // Three-byte start codes.
        let mut ab3 = Vec::new();
        for u in units {
            ab3.extend_from_slice(&[0, 0, 1]);
            ab3.extend_from_slice(u);
        }
        check_hdr10(hevc_picture_hdr(&ab3).expect("SEI after 3-byte start codes"));

        // No SEI before the slice: nothing.
        let mut plain = Vec::new();
        for u in [&aud, &idr, &late_sei] {
            plain.extend_from_slice(&[0, 0, 0, 1]);
            plain.extend_from_slice(u);
        }
        assert_eq!(hevc_picture_hdr(&plain), None);
        assert_eq!(hevc_picture_hdr(&[]), None);
        assert_eq!(hevc_picture_hdr(&[0, 0, 1]), None);
    }

    pub const HDR10: Color = Color {
        primaries: 9,
        transfer: 16,
        matrix: 9,
        range: 1,
    };
    pub const BT709_FULL: Color = Color {
        primaries: 1,
        transfer: 1,
        matrix: 1,
        range: 2,
    };

    /// The hvcC of an HDR10 film: colours in its SPS, light levels 1000 and 400 in an SEI.
    pub fn hdr10_hvcc() -> Vec<u8> {
        let levels = build_sei_nal(&[(144, vec![0x03, 0xE8, 0x01, 0x90])]);
        let sps = build_hevc_sps_complex(Some(HDR10));
        build_hvcc(2, 0xFA, &[(33, sps), (39, levels)])
    }

    #[test]
    fn a_complex_hevc_sps_gives_its_depth_and_colours() {
        let sps = build_hevc_sps_complex(Some(HDR10));
        let want = HevcSps {
            id: 0,
            bit_depth: Some(10),
            color: Some(HDR10),
        };
        assert_eq!(hevc_sps(&sps), Some(want));
        let plain = hevc_sps(&build_hevc_sps_complex(None)).unwrap();
        assert_eq!((plain.bit_depth, plain.color), (Some(10), None));
        // Another kind of unit, and one cut short.
        assert_eq!(hevc_sps(&[34 << 1, 1, 0, 0]), None);
        assert_eq!(hevc_sps(&sps[..10]), None);
    }

    #[test]
    fn hevc_sei_parses_mastering_display_and_cll_after_long_user_data() {
        // Mastering Display: DCI-P3 primaries in G, B, R, White order + 1000 / 0.005 cd/m².
        let mut mdcv = Vec::new();
        for v in [
            13_250u16, 34_500, // G (0.265, 0.690)
            7_500, 3_000, // B (0.150, 0.060)
            34_000, 16_000, // R (0.680, 0.320)
            15_635, 16_450, // White (0.3127, 0.3290)
        ] {
            mdcv.extend_from_slice(&v.to_be_bytes());
        }
        mdcv.extend_from_slice(&10_000_000u32.to_be_bytes()); // 1000.0 cd/m²
        mdcv.extend_from_slice(&50u32.to_be_bytes()); // 0.005 cd/m² (contains 0x00 0x00 -> EPB)

        let mut clli = Vec::new();
        clli.extend_from_slice(&1000u16.to_be_bytes());
        clli.extend_from_slice(&400u16.to_be_bytes());

        let sei = build_sei_nal(&[
            (5, vec![0x42; 300]), // multi-byte 0xFF payloadSize
            (137, mdcv),
            (144, clli),
        ]);
        let mut hdr = HdrStatic::default();
        assert!(read_sei(&sei, &mut hdr));
        assert_eq!(hdr.primaries[0], (0.68, 0.32)); // R
        assert_eq!(hdr.primaries[1], (0.265, 0.69)); // G
        assert_eq!(hdr.primaries[2], (0.15, 0.06)); // B
        assert_eq!(hdr.white, (0.3127, 0.329));
        assert_eq!(hdr.max_luminance, 1000.0);
        assert_eq!(hdr.min_luminance, 0.005);
        assert_eq!((hdr.max_cll, hdr.max_fall), (1000, 400));
    }

    #[test]
    fn an_hevc_setup_record_fills_in_only_what_the_container_left_out() {
        let filled = |color, hdr| {
            let mut v = VideoParams {
                color,
                hdr,
                ..VideoParams::default()
            };
            fill_in(&mut v, &Codec::Hevc, &hdr10_hvcc());
            (v.color, v.hdr.unwrap())
        };
        let levels = |max_cll, max_fall| HdrStatic {
            max_cll,
            max_fall,
            ..HdrStatic::default()
        };
        assert_eq!(filled(Color::default(), None), (HDR10, levels(1000, 400)));
        // What the container says stays.
        let said = Some(levels(600, 250));
        assert_eq!(filled(BT709_FULL, said), (BT709_FULL, levels(600, 250)));
        // 2 means "unspecified", so it is as good as nothing.
        let mixed = Color {
            primaries: 2,
            transfer: 1,
            matrix: 0,
            range: 2,
        };
        let want = Color {
            primaries: 9,
            transfer: 1,
            matrix: 9,
            range: 2,
        };
        assert_eq!(filled(mixed, None).0, want);
    }

    #[test]
    fn the_mastering_screen_and_the_light_levels_fill_in_apart() {
        let screen = HdrStatic {
            max_luminance: 1000.0,
            min_luminance: 0.005,
            max_cll: 1000,
            max_fall: 400,
            ..HdrStatic::default()
        };
        let mut hdr = Some(HdrStatic {
            max_cll: 500,
            max_fall: 200,
            ..HdrStatic::default()
        });
        merge_hdr(&mut hdr, screen);
        let h = hdr.unwrap();
        assert_eq!((h.max_cll, h.max_fall), (500, 200));
        assert_eq!(h.max_luminance, 1000.0);
    }

    #[test]
    fn an_h264_setup_record_gives_its_colours() {
        for (sps, want) in [
            (build_h264_sps(110, 0, true, HDR10), HDR10),
            (build_h264_sps(77, 1, false, BT709_FULL), BT709_FULL),
        ] {
            let mut avcc = vec![1, 110, 0, 51, 0xFF, 0xE1];
            avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            avcc.extend_from_slice(&sps);
            avcc.push(0); // no PPS
            let mut v = VideoParams::default();
            fill_in(&mut v, &Codec::H264, &avcc);
            assert_eq!(v.color, want);
        }
    }
}
