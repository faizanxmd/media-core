//! From the engine's start-code pictures to what VideoToolbox takes, plus the portable
//! bookkeeping behind `mac::video` (parameter-set ID merging, IRAP detection, 10-bit/HDR10
//! metadata helpers, in-flight frame tracking, and unified frame caps) so every piece is
//! unit-tested on any host.
//!
//! The engine hands decoders H.264 and HEVC in Annex B (start codes), with the parameter sets
//! as `csd`, as MediaCodec wants them. VideoToolbox wants the parameter sets apart, to make a
//! format description, and each picture as 4-byte length-prefixed NAL units. Parameter sets
//! repeated inside the stream are taken out (keyed by `(kind, id)` so multi-PPS streams don't
//! clobber each other), as are access unit delimiters and Dolby Vision's own NAL units, which
//! it doesn't read.

use coreplayer::codec::nal::{hvcc_bit_depth, split_annexb};
use coreplayer::codec::DecoderConfig;
use coreplayer::media::HdrStatic;
use std::collections::BTreeMap;

/// Unified cap on `ready + shown + in_flight` frames for 4K (>1080p) streams, bounding
/// IOSurface memory while leaving headroom above `REORDER_DEPTH` (6) + engine `MAX_HELD` (2).
pub const MAX_FRAMES_4K: usize = 10;
/// Unified cap on `ready + shown + in_flight` frames for HD/SD streams.
pub const MAX_FRAMES_HD: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    H264,
    Hevc,
}

impl Family {
    /// The family a decoder MIME type is decoded as (Dolby Vision 8: its HEVC base layer).
    pub fn of(mime: &str) -> Option<Family> {
        match mime {
            "video/avc" => Some(Family::H264),
            "video/hevc" | "video/dolby-vision" => Some(Family::Hevc),
            _ => None,
        }
    }

    pub fn nal_type(self, header: u8) -> u8 {
        match self {
            Family::H264 => header & 0x1f,
            Family::Hevc => (header >> 1) & 0x3f,
        }
    }

    /// Where a NAL unit of `ty` goes among the parameter sets (VPS, SPS, PPS), if it is one.
    fn param_slot(self, ty: u8) -> Option<usize> {
        match (self, ty) {
            (Family::H264, 7) => Some(0),
            (Family::H264, 8) => Some(1),
            (Family::Hevc, 32) => Some(0),
            (Family::Hevc, 33) => Some(1),
            (Family::Hevc, 34) => Some(2),
            _ => None,
        }
    }

    fn slots(self) -> usize {
        match self {
            Family::H264 => 2,
            Family::Hevc => 3,
        }
    }

    /// True if `ty` is an IDR (H.264) or IRAP (HEVC BLA/IDR/CRA) picture slice.
    fn is_irap_type(self, ty: u8) -> bool {
        match self {
            Family::H264 => ty == 5,
            Family::Hevc => (16..=23).contains(&ty),
        }
    }

    /// NAL units VideoToolbox is better off without: access unit delimiters, and Dolby
    /// Vision's RPU (62) and enhancement layer (63), which only a DV display pipeline reads.
    fn dropped(self, ty: u8) -> bool {
        match self {
            Family::H264 => ty == 9,
            Family::Hevc => matches!(ty, 35 | 62 | 63),
        }
    }
}

/// Strips H.264/HEVC emulation prevention bytes (`00 00 03` -> `00 00`).
fn rbsp(data: &[u8]) -> Vec<u8> {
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

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn total_bits(&self) -> usize {
        self.data.len().saturating_mul(8)
    }

    fn bit(&mut self) -> Option<u8> {
        if self.pos >= self.total_bits() {
            return None;
        }
        let byte = self.data[self.pos >> 3];
        let shift = 7 - (self.pos & 7);
        self.pos += 1;
        Some((byte >> shift) & 1)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u32;
        }
        Some(v)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.pos.checked_add(n)?;
        if end > self.total_bits() {
            return None;
        }
        self.pos = end;
        Some(())
    }

    fn ue(&mut self) -> Option<u32> {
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
}

/// ITU-T H.265 7.3.3 `profile_tier_level(1, max_sub_layers_minus1)`.
fn skip_hevc_ptl(r: &mut BitReader, max_sub_layers_minus1: usize) -> Option<()> {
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

/// Parses `(sps_seq_parameter_set_id, Option<max_bit_depth>)` from an HEVC SPS NAL unit.
fn parse_hevc_sps_id_and_depth(nal: &[u8]) -> Option<(u32, Option<u8>)> {
    if nal.len() < 3 || (nal[0] & 0x80) != 0 || ((nal[0] >> 1) & 0x3f) != 33 {
        return None;
    }
    let data = rbsp(&nal[2..]);
    let mut r = BitReader::new(&data);
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers = r.bits(3)? as usize;
    if max_sub_layers > 6 {
        return None;
    }
    r.bit()?; // sps_temporal_id_nesting_flag
    skip_hevc_ptl(&mut r, max_sub_layers)?;
    let sps_id = r.ue()?;
    if sps_id > 15 {
        return None;
    }
    let depth = (|| -> Option<u8> {
        let chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bit()?; // separate_colour_plane_flag
        }
        r.ue()?; // pic_width_in_luma_samples
        r.ue()?; // pic_height_in_luma_samples
        if r.bit()? != 0 {
            for _ in 0..4 {
                r.ue()?;
            }
        }
        let luma_minus8 = r.ue()?;
        let chroma_minus8 = r.ue()?;
        Some(8u8.saturating_add(luma_minus8.max(chroma_minus8).min(8) as u8))
    })();
    Some((sps_id, depth))
}

/// Parses the bitstream parameter-set ID of an H.264 SPS/PPS or HEVC VPS/SPS/PPS NAL unit.
pub fn param_id(f: Family, nal: &[u8]) -> Option<u32> {
    let &first = nal.first()?;
    if first & 0x80 != 0 {
        return None;
    }
    let ty = f.nal_type(first);
    match (f, ty) {
        (Family::H264, 7) => {
            if nal.len() < 5 {
                return None;
            }
            let data = rbsp(&nal[1..]);
            let mut r = BitReader::new(&data);
            r.skip(24)?; // profile_idc + constraints + level_idc
            let id = r.ue()?;
            (id <= 31).then_some(id)
        }
        (Family::H264, 8) => {
            if nal.len() < 2 {
                return None;
            }
            let data = rbsp(&nal[1..]);
            let mut r = BitReader::new(&data);
            let id = r.ue()?;
            (id <= 255).then_some(id)
        }
        (Family::Hevc, 32) => {
            if nal.len() < 3 {
                return None;
            }
            let data = rbsp(&nal[2..]);
            let mut r = BitReader::new(&data);
            r.bits(4)
        }
        (Family::Hevc, 33) => parse_hevc_sps_id_and_depth(nal).map(|(id, _)| id),
        (Family::Hevc, 34) => {
            if nal.len() < 3 {
                return None;
            }
            let data = rbsp(&nal[2..]);
            let mut r = BitReader::new(&data);
            let id = r.ue()?;
            (id <= 63).then_some(id)
        }
        _ => None,
    }
}

/// Key within a parameter-set slot: parsed bitstream ID when available, else raw bytes so
/// synthetic/truncated sets still deduplicate deterministically.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ParamKey {
    Id(u32),
    Raw(Vec<u8>),
}

fn insert_param(map: &mut BTreeMap<(usize, ParamKey), Vec<u8>>, f: Family, nal: &[u8]) -> bool {
    let Some(&first) = nal.first() else {
        return false;
    };
    let Some(slot) = f.param_slot(f.nal_type(first)) else {
        return false;
    };
    let key = match param_id(f, nal) {
        Some(id) => ParamKey::Id(id),
        None => ParamKey::Raw(nal.to_vec()),
    };
    map.insert((slot, key), nal.to_vec());
    true
}

fn has_all_slots(map: &BTreeMap<(usize, ParamKey), Vec<u8>>, f: Family) -> bool {
    (0..f.slots()).all(|slot| map.keys().any(|(s, _)| *s == slot))
}

/// The parameter sets, in deterministic `(kind, id)` order as the format description takes them:
/// SPS, PPS for H.264; VPS, SPS, PPS for HEVC. None unless every required kind is present.
pub fn param_sets(f: Family, annexb: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut map = BTreeMap::new();
    for (s, e) in split_annexb(annexb) {
        if s < e {
            insert_param(&mut map, f, &annexb[s..e]);
        }
    }
    if !has_all_slots(&map, f) {
        return None;
    }
    Some(map.into_values().collect())
}

/// Converts one Annex B access unit into `out` (cleared first): every NAL unit but parameter
/// sets and the dropped kinds, each after its 4-byte big-endian length. Returns any parameter
/// sets carried by the access unit (even a partial update such as an in-band PPS), in
/// deterministic `(kind, id)` order.
pub fn to_length_prefixed(f: Family, annexb: &[u8], out: &mut Vec<u8>) -> Option<Vec<Vec<u8>>> {
    out.clear();
    let mut map = BTreeMap::new();
    for (s, e) in split_annexb(annexb) {
        if s >= e {
            continue;
        }
        let nal = &annexb[s..e];
        let ty = f.nal_type(nal[0]);
        if f.param_slot(ty).is_some() {
            insert_param(&mut map, f, nal);
            continue;
        }
        if f.dropped(ty) {
            continue;
        }
        let n = (e - s) as u32;
        out.extend_from_slice(&n.to_be_bytes());
        out.extend_from_slice(nal);
    }
    (!map.is_empty()).then(|| map.into_values().collect())
}

/// Merges in-band parameter sets `delta` into `current`, keyed by `(kind, id)` so updating one
/// PPS (or SPS/VPS) never clobbers other active IDs of the same kind. Returns a complete list
/// in deterministic `(kind, id)` order if every required kind is present.
pub fn merge_param_sets(
    f: Family,
    current: Option<&[Vec<u8>]>,
    delta: &[Vec<u8>],
) -> Option<Vec<Vec<u8>>> {
    let mut map = BTreeMap::new();
    if let Some(cur) = current {
        for nal in cur {
            insert_param(&mut map, f, nal);
        }
    }
    for nal in delta {
        insert_param(&mut map, f, nal);
    }
    if !has_all_slots(&map, f) {
        return None;
    }
    Some(map.into_values().collect())
}

/// True when a 4-byte length-prefixed access unit contains an H.264 IDR or HEVC IRAP slice.
pub fn length_prefixed_has_irap(f: Family, lp: &[u8]) -> bool {
    let mut p = 0usize;
    while p + 4 <= lp.len() {
        let n = u32::from_be_bytes([lp[p], lp[p + 1], lp[p + 2], lp[p + 3]]) as usize;
        p += 4;
        if n == 0 || p.checked_add(n).is_none_or(|e| e > lp.len()) {
            break;
        }
        let head = lp[p];
        if head & 0x80 == 0 && f.is_irap_type(f.nal_type(head)) {
            return true;
        }
        p += n;
    }
    false
}

/// Max luma/chroma bit depth reported by any HEVC SPS in `params`.
pub fn hevc_bit_depth(params: &[Vec<u8>]) -> Option<u8> {
    params
        .iter()
        .filter_map(|nal| parse_hevc_sps_id_and_depth(nal).and_then(|(_, depth)| depth))
        .max()
}

/// True when an HEVC stream requires a 10-bit pixel buffer (`x420`) rather than 8-bit (`420v`).
/// Checks Dolby Vision MIME, Main 10 / HDR10 profiles, HDR colour/metadata, SPS bit depth > 8,
/// and raw hvcC bit depth > 8 when present.
pub fn hevc_ten_bit(cfg: &DecoderConfig, params: Option<&[Vec<u8>]>) -> bool {
    if Family::of(cfg.mime) != Some(Family::Hevc) {
        return false;
    }
    if cfg.mime == "video/dolby-vision" || matches!(cfg.profile, Some(0x02 | 0x1000)) {
        return true;
    }
    if cfg
        .video
        .as_ref()
        .is_some_and(|v| v.color.is_hdr() || v.hdr.is_some())
    {
        return true;
    }
    if params.and_then(hevc_bit_depth).is_some_and(|b| b > 8) {
        return true;
    }
    cfg.csd
        .iter()
        .filter_map(|c| hvcc_bit_depth(c))
        .any(|b| b > 8)
}

/// Packs SMPTE ST 2086 mastering display colour volume (24 bytes, big-endian) as required by
/// CoreMedia's `kCMFormatDescriptionExtension_MasteringDisplayColorVolume` (`mdcv`).
/// Returns `None` when mastering luminance is unset or non-positive.
pub fn hdr10_mastering_display(hdr: &HdrStatic) -> Option<[u8; 24]> {
    if !hdr.max_luminance.is_finite() || hdr.max_luminance <= 0.0 {
        return None;
    }
    let xy = |v: f32| -> u16 {
        if !v.is_finite() {
            return 0;
        }
        (v as f64 * 50_000.0).round().clamp(0.0, 50_000.0) as u16
    };
    let lum = |v: f32| -> u32 {
        if !v.is_finite() || v <= 0.0 {
            return 0;
        }
        (v as f64 * 10_000.0).round().clamp(0.0, u32::MAX as f64) as u32
    };
    // `HdrStatic.primaries` is [R, G, B]; SMPTE ST 2086 / mdcv / SEI 137 order is G, B, R, White.
    let [r, g, b] = hdr.primaries;
    let w = hdr.white;
    let mut out = [0u8; 24];
    out[0..2].copy_from_slice(&xy(g.0).to_be_bytes());
    out[2..4].copy_from_slice(&xy(g.1).to_be_bytes());
    out[4..6].copy_from_slice(&xy(b.0).to_be_bytes());
    out[6..8].copy_from_slice(&xy(b.1).to_be_bytes());
    out[8..10].copy_from_slice(&xy(r.0).to_be_bytes());
    out[10..12].copy_from_slice(&xy(r.1).to_be_bytes());
    out[12..14].copy_from_slice(&xy(w.0).to_be_bytes());
    out[14..16].copy_from_slice(&xy(w.1).to_be_bytes());
    out[16..20].copy_from_slice(&lum(hdr.max_luminance).to_be_bytes());
    out[20..24].copy_from_slice(&lum(hdr.min_luminance).to_be_bytes());
    Some(out)
}

/// Packs CTA-861.3 content light level info (4 bytes, big-endian) as required by CoreMedia's
/// `kCMFormatDescriptionExtension_ContentLightLevelInfo` (`clli`).
/// Returns `None` when both `max_cll` and `max_fall` are 0.
pub fn hdr10_content_light_level(hdr: &HdrStatic) -> Option<[u8; 4]> {
    if hdr.max_cll == 0 && hdr.max_fall == 0 {
        return None;
    }
    let mut out = [0u8; 4];
    out[0..2].copy_from_slice(&hdr.max_cll.to_be_bytes());
    out[2..4].copy_from_slice(&hdr.max_fall.to_be_bytes());
    Some(out)
}

/// Unified decoded + in-flight frame budget for a picture of `width x height`.
pub fn frame_cap(width: u32, height: u32) -> usize {
    if (width as u64).saturating_mul(height as u64) > 1920 * 1080 {
        MAX_FRAMES_4K
    } else {
        MAX_FRAMES_HD
    }
}

/// Tracks submitted VideoToolbox frames by unique sequence token and flush generation.
///
/// Removing by token instead of comparing a global delivery counter guarantees that a refused
/// `VTDecompressionSessionDecodeFrame` call never leaks `in_flight` even when earlier async
/// frames complete concurrently on VideoToolbox's callback thread.
#[derive(Debug)]
pub struct InFlight {
    next_token: u64,
    gen: usize,
    pending: BTreeMap<u64, usize>,
}

impl Default for InFlight {
    fn default() -> Self {
        Self {
            next_token: 1,
            gen: 0,
            pending: BTreeMap::new(),
        }
    }
}

impl InFlight {
    /// Allocates a unique token in the current generation before submitting a frame.
    pub fn submit(&mut self) -> u64 {
        let mut token = self.next_token;
        if token == 0 {
            token = 1;
        }
        self.next_token = token.wrapping_add(1);
        self.pending.insert(token, self.gen);
        token
    }

    /// Marks `token` completed in the decode callback.
    /// Returns `Some(true)` if the frame belongs to the current generation, `Some(false)` if it
    /// is stale (pre-flush), or `None` if it was already cancelled or unknown.
    pub fn complete(&mut self, token: u64) -> Option<bool> {
        self.pending.remove(&token).map(|g| g == self.gen)
    }

    /// Undoes `submit(token)` when `VTDecompressionSessionDecodeFrame` returns a non-zero status.
    /// No-op if the output callback already ran synchronously for `token`.
    pub fn cancel(&mut self, token: u64) -> bool {
        self.pending.remove(&token).is_some()
    }

    /// Advances the generation so frames already in flight are ignored when their callbacks land.
    pub fn flush(&mut self) {
        self.gen = self.gen.wrapping_add(1);
    }

    /// Total frames still inside VideoToolbox across all generations.
    pub fn total(&self) -> usize {
        self.pending.len()
    }

    /// Frames still inside VideoToolbox for the current generation only.
    pub fn current(&self) -> usize {
        self.pending.values().filter(|&&g| g == self.gen).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::codec::nal::hevc_sei_hdr;
    use coreplayer::media::{Color, VideoParams};

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for n in nals {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend_from_slice(n);
        }
        v
    }

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                used: 0,
            }
        }
        fn bit(&mut self, b: u8) {
            self.cur = (self.cur << 1) | (b & 1);
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }
        fn bits(&mut self, val: u32, n: u32) {
            for i in (0..n).rev() {
                self.bit(((val >> i) & 1) as u8);
            }
        }
        fn ue(&mut self, val: u32) {
            let code = val as u64 + 1;
            let bits = 64 - code.leading_zeros();
            for _ in 0..(bits - 1) {
                self.bit(0);
            }
            for i in (0..bits).rev() {
                self.bit(((code >> i) & 1) as u8);
            }
        }
        fn finish(mut self) -> Vec<u8> {
            self.bit(1);
            if self.used > 0 {
                self.bytes.push(self.cur << (8 - self.used));
            }
            self.bytes
        }
    }

    fn h264_sps(id: u32, tail: u8) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(100, 8); // High
        w.bits(0, 8);
        w.bits(41, 8);
        w.ue(id);
        w.bits(tail as u32, 8);
        let mut nal = vec![0x67];
        nal.extend_from_slice(&w.finish());
        nal
    }

    fn h264_pps(id: u32, sps_id: u32, tail: u8) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(id);
        w.ue(sps_id);
        w.bits(tail as u32, 8);
        let mut nal = vec![0x68];
        nal.extend_from_slice(&w.finish());
        nal
    }

    fn hevc_vps(id: u32, tail: u8) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(id, 4);
        w.bits(tail as u32, 12);
        let mut nal = vec![32 << 1, 1];
        nal.extend_from_slice(&w.finish());
        nal
    }

    fn hevc_sps(id: u32, bit_depth_luma: u8, bit_depth_chroma: u8) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(0, 4); // vps_id
        w.bits(0, 3); // max_sub_layers_minus1 = 0
        w.bit(1); // temporal_id_nesting_flag
        w.bits(0, 32);
        w.bits(0, 32);
        w.bits(0, 32); // 96-bit PTL
        w.ue(id);
        w.ue(1); // chroma_format_idc = 4:2:0
        w.ue(3840);
        w.ue(2160);
        w.bit(0); // conformance_window_flag
        w.ue(bit_depth_luma.saturating_sub(8) as u32);
        w.ue(bit_depth_chroma.saturating_sub(8) as u32);
        let mut nal = vec![33 << 1, 1];
        nal.extend_from_slice(&w.finish());
        nal
    }

    fn hevc_pps(id: u32, sps_id: u32, tail: u8) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(id);
        w.ue(sps_id);
        w.bits(tail as u32, 8);
        let mut nal = vec![34 << 1, 1];
        nal.extend_from_slice(&w.finish());
        nal
    }

    #[test]
    fn families_by_mime() {
        assert_eq!(Family::of("video/avc"), Some(Family::H264));
        assert_eq!(Family::of("video/dolby-vision"), Some(Family::Hevc));
        assert_eq!(Family::of("video/av01"), None);
    }

    #[test]
    fn hevc_parameter_sets_come_out_in_order() {
        let vps: &[u8] = &[0x40, 0x01, 0xaa];
        let sps: &[u8] = &[0x42, 0x01, 0xbb];
        let pps: &[u8] = &[0x44, 0x01, 0xcc];
        // csd lists them in any order, maybe more than once.
        let csd = au(&[pps, sps, vps, sps]);
        let sets = param_sets(Family::Hevc, &csd).unwrap();
        assert_eq!(sets, [vps.to_vec(), sps.to_vec(), pps.to_vec()]);
        // Without a PPS there is no format description to make.
        assert!(param_sets(Family::Hevc, &au(&[vps, sps])).is_none());
    }

    #[test]
    fn h264_pictures_get_lengths_and_lose_delimiters() {
        let aud: &[u8] = &[0x09, 0xf0];
        let idr: &[u8] = &[0x65, 1, 2, 3, 4];
        let mut out = Vec::new();
        let sets = to_length_prefixed(Family::H264, &au(&[aud, idr]), &mut out);
        assert!(sets.is_none());
        assert_eq!(out, [0, 0, 0, 5, 0x65, 1, 2, 3, 4]);
    }

    #[test]
    fn repeated_parameter_sets_are_taken_out() {
        let sps: &[u8] = &[0x67, 0x64, 0x00, 0x28];
        let pps: &[u8] = &[0x68, 0xee];
        let idr: &[u8] = &[0x65, 9];
        let mut out = Vec::new();
        let sets = to_length_prefixed(Family::H264, &au(&[sps, pps, idr]), &mut out).unwrap();
        assert_eq!(sets, [sps.to_vec(), pps.to_vec()]);
        assert_eq!(out, [0, 0, 0, 2, 0x65, 9]);
    }

    #[test]
    fn dolby_vision_nal_units_are_dropped() {
        // HEVC type 1 slice, then an RPU (62 << 1 = 0x7c) and an enhancement layer (0x7e).
        let slice: &[u8] = &[0x02, 0x01, 7];
        let rpu: &[u8] = &[0x7c, 0x01, 8, 8];
        let el: &[u8] = &[0x7e, 0x01, 9];
        let mut out = Vec::new();
        assert!(to_length_prefixed(Family::Hevc, &au(&[slice, rpu, el]), &mut out).is_none());
        assert_eq!(out, [0, 0, 0, 3, 0x02, 0x01, 7]);
    }

    #[test]
    fn three_byte_start_codes_work_too() {
        let mut v = vec![0, 0, 1, 0x65, 5];
        v.extend_from_slice(&[0, 0, 1, 0x41, 6]);
        let mut out = Vec::new();
        to_length_prefixed(Family::H264, &v, &mut out);
        assert_eq!(out, [0, 0, 0, 2, 0x65, 5, 0, 0, 0, 2, 0x41, 6]);
    }

    #[test]
    fn parses_h264_and_hevc_parameter_set_ids() {
        assert_eq!(param_id(Family::H264, &h264_sps(0, 1)), Some(0));
        assert_eq!(param_id(Family::H264, &h264_sps(5, 1)), Some(5));
        assert_eq!(param_id(Family::H264, &h264_pps(0, 0, 1)), Some(0));
        assert_eq!(param_id(Family::H264, &h264_pps(12, 5, 1)), Some(12));
        assert_eq!(param_id(Family::Hevc, &hevc_vps(3, 1)), Some(3));
        assert_eq!(param_id(Family::Hevc, &hevc_sps(2, 10, 10)), Some(2));
        assert_eq!(param_id(Family::Hevc, &hevc_pps(7, 2, 1)), Some(7));
    }

    #[test]
    fn merge_param_sets_preserves_other_pps_ids_and_order() {
        let vps0 = hevc_vps(0, 1);
        let sps0 = hevc_sps(0, 10, 10);
        let pps0 = hevc_pps(0, 0, 0x11);
        let pps1 = hevc_pps(1, 0, 0x22);
        let pps1_updated = hevc_pps(1, 0, 0x33);
        let pps2 = hevc_pps(2, 0, 0x44);

        // Initial csd arrives out of order: PPS 1 before PPS 0.
        let initial = param_sets(Family::Hevc, &au(&[&pps1, &sps0, &pps0, &vps0])).unwrap();
        assert_eq!(
            initial,
            vec![vps0.clone(), sps0.clone(), pps0.clone(), pps1.clone()]
        );

        // In-band update to PPS 1 keeps PPS 0 intact and stays deterministically ordered.
        let after_update = merge_param_sets(
            Family::Hevc,
            Some(&initial),
            std::slice::from_ref(&pps1_updated),
        )
        .unwrap();
        assert_eq!(
            after_update,
            vec![
                vps0.clone(),
                sps0.clone(),
                pps0.clone(),
                pps1_updated.clone()
            ]
        );

        // Adding PPS 2 preserves PPS 0 and updated PPS 1.
        let after_add = merge_param_sets(
            Family::Hevc,
            Some(&after_update),
            std::slice::from_ref(&pps2),
        )
        .unwrap();
        assert_eq!(after_add, vec![vps0, sps0, pps0, pps1_updated, pps2]);
    }

    #[test]
    fn h264_merge_preserves_multiple_sps_and_pps() {
        let sps0 = h264_sps(0, 1);
        let sps1 = h264_sps(1, 2);
        let pps0 = h264_pps(0, 0, 1);
        let pps1 = h264_pps(1, 1, 2);
        let pps0_v2 = h264_pps(0, 0, 9);

        let cur = param_sets(Family::H264, &au(&[&pps1, &sps1, &pps0, &sps0])).unwrap();
        assert_eq!(cur, vec![sps0.clone(), sps1.clone(), pps0, pps1.clone()]);

        let merged =
            merge_param_sets(Family::H264, Some(&cur), std::slice::from_ref(&pps0_v2)).unwrap();
        assert_eq!(merged, vec![sps0, sps1, pps0_v2, pps1]);
    }

    #[test]
    fn detects_irap_and_idr_in_length_prefixed_au() {
        let mut lp = Vec::new();
        // H.264 non-IDR slice (type 1) vs IDR slice (type 5).
        to_length_prefixed(Family::H264, &au(&[&[0x41, 1, 2]]), &mut lp);
        assert!(!length_prefixed_has_irap(Family::H264, &lp));
        to_length_prefixed(Family::H264, &au(&[&[0x06, 1], &[0x65, 1, 2]]), &mut lp);
        assert!(length_prefixed_has_irap(Family::H264, &lp));

        // HEVC TRAIL_R (type 1) vs IDR_W_RADL (type 19) and CRA_NUT (type 21).
        to_length_prefixed(Family::Hevc, &au(&[&[1 << 1, 1, 9]]), &mut lp);
        assert!(!length_prefixed_has_irap(Family::Hevc, &lp));
        to_length_prefixed(Family::Hevc, &au(&[&[19 << 1, 1, 9]]), &mut lp);
        assert!(length_prefixed_has_irap(Family::Hevc, &lp));
        to_length_prefixed(Family::Hevc, &au(&[&[21 << 1, 1, 9]]), &mut lp);
        assert!(length_prefixed_has_irap(Family::Hevc, &lp));
    }

    #[test]
    fn detects_ten_bit_from_sps_profile_and_hdr() {
        let base_cfg = DecoderConfig {
            mime: "video/hevc",
            csd: Vec::new(),
            profile: Some(0x01), // Main (8-bit profile)
            video: Some(VideoParams::default()),
            audio: None,
            max_input: 1 << 20,
            filters: Vec::new(),
            refs: None,
            label: "HEVC".into(),
        };
        let sps8 = vec![hevc_sps(0, 8, 8)];
        let sps10 = vec![hevc_sps(0, 10, 10)];
        assert_eq!(hevc_bit_depth(&sps8), Some(8));
        assert_eq!(hevc_bit_depth(&sps10), Some(10));
        assert!(!hevc_ten_bit(&base_cfg, Some(&sps8)));
        // 10-bit SPS triggers ten_bit even when profile is unmarked/Main.
        assert!(hevc_ten_bit(&base_cfg, Some(&sps10)));
        // PQ transfer triggers ten_bit even without SPS.
        let mut pq_cfg = base_cfg.clone();
        pq_cfg.video = Some(VideoParams {
            color: Color {
                transfer: Color::TRANSFER_PQ,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(hevc_ten_bit(&pq_cfg, None));
        // Main 10 profile triggers ten_bit.
        let mut m10_cfg = base_cfg.clone();
        m10_cfg.profile = Some(0x02);
        assert!(hevc_ten_bit(&m10_cfg, None));
        // Raw hvcC record with 10-bit luma depth triggers ten_bit even with Main profile.
        let mut hvcc10 = vec![0u8; 23];
        hvcc10[0] = 1;
        hvcc10[1] = 1; // profile 1
        hvcc10[17] = 0xFA; // reserved 0xF8 | bitDepthLumaMinus8 = 2 (10-bit)
        let mut hvcc_cfg = base_cfg.clone();
        hvcc_cfg.csd = vec![hvcc10];
        assert!(hevc_ten_bit(&hvcc_cfg, None));
        // H.264 stays 8-bit.
        let mut avc_cfg = base_cfg;
        avc_cfg.mime = "video/avc";
        assert!(!hevc_ten_bit(&avc_cfg, Some(&sps10)));
    }

    #[test]
    fn hdr10_mdcv_and_clli_round_trip_with_sei_parser() {
        let hdr = HdrStatic {
            primaries: [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046)], // BT.2020 R, G, B
            white: (0.3127, 0.3290),                                     // D65
            max_luminance: 1000.0,
            min_luminance: 0.0001,
            max_cll: 1200,
            max_fall: 400,
        };
        let mdcv = hdr10_mastering_display(&hdr).unwrap();
        let clli = hdr10_content_light_level(&hdr).unwrap();

        // Build a synthetic prefix SEI NAL containing payload 137 (mdcv) and 144 (clli)
        // and verify `coreplayer::codec::nal::hevc_sei_hdr` decodes the exact same values.
        let mut sei = vec![39 << 1, 1, 137, 24];
        sei.extend_from_slice(&mdcv);
        sei.extend_from_slice(&[144, 4]);
        sei.extend_from_slice(&clli);
        sei.push(0x80);
        let parsed = hevc_sei_hdr(&sei).unwrap();
        assert!((parsed.primaries[0].0 - hdr.primaries[0].0).abs() < 1e-4);
        assert!((parsed.primaries[1].1 - hdr.primaries[1].1).abs() < 1e-4);
        assert!((parsed.primaries[2].0 - hdr.primaries[2].0).abs() < 1e-4);
        assert!((parsed.white.0 - hdr.white.0).abs() < 1e-4);
        assert!((parsed.max_luminance - 1000.0).abs() < 1e-3);
        assert!((parsed.min_luminance - 0.0001).abs() < 1e-5);
        assert_eq!(parsed.max_cll, 1200);
        assert_eq!(parsed.max_fall, 400);

        // Unset HDR metadata emits None.
        let empty = HdrStatic::default();
        assert!(hdr10_mastering_display(&empty).is_none());
        assert!(hdr10_content_light_level(&empty).is_none());
    }

    #[test]
    fn inflight_tokens_do_not_leak_when_other_frames_finish_during_refusal() {
        let mut t = InFlight::default();
        let f1 = t.submit();
        let f2 = t.submit();
        assert_eq!((t.total(), t.current()), (2, 2));

        // Frame 3 is submitted, frame 1 completes concurrently on VT's callback thread,
        // and then VT refuses frame 3 synchronously without calling the callback for frame 3.
        let f3 = t.submit();
        assert_eq!(t.complete(f1), Some(true));
        assert!(t.cancel(f3));
        assert_eq!((t.total(), t.current()), (1, 1));

        // Frame 4 is refused AFTER VT invoked its callback synchronously: cancel is a no-op.
        let f4 = t.submit();
        assert_eq!(t.complete(f4), Some(true));
        assert!(!t.cancel(f4));
        assert_eq!((t.total(), t.current()), (1, 1));

        // Flush advances generation: frame 2 stays in total until its callback arrives,
        // while current drops to 0 immediately.
        t.flush();
        assert_eq!((t.total(), t.current()), (1, 0));
        let f5 = t.submit();
        assert_eq!((t.total(), t.current()), (2, 1));
        assert_eq!(t.complete(f2), Some(false)); // stale
        assert_eq!((t.total(), t.current()), (1, 1));
        assert_eq!(t.complete(f5), Some(true)); // current
        assert_eq!((t.total(), t.current()), (0, 0));
    }

    #[test]
    fn frame_cap_tightens_for_4k() {
        assert_eq!(frame_cap(1920, 1080), MAX_FRAMES_HD);
        assert_eq!(frame_cap(1280, 720), MAX_FRAMES_HD);
        assert_eq!(frame_cap(3840, 2160), MAX_FRAMES_4K);
        assert_eq!(frame_cap(2560, 1440), MAX_FRAMES_4K);
        assert_eq!(frame_cap(0, 0), MAX_FRAMES_HD);
    }
}
