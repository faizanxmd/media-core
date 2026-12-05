//! From the engine's start-code pictures to what VideoToolbox takes.
//!
//! The engine hands decoders H.264 and HEVC in Annex B (start codes), with the parameter sets
//! as `csd`, as MediaCodec wants them. VideoToolbox wants the parameter sets apart, to make a
//! format description, and each picture as 4-byte length-prefixed NAL units. Parameter sets
//! repeated inside the stream are taken out (a changed one makes a new decoder session), as
//! are access unit delimiters and Dolby Vision's own NAL units, which it doesn't read.

use coreplayer::codec::nal::split_annexb;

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

    fn nal_type(self, header: u8) -> u8 {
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

    /// NAL units VideoToolbox is better off without: access unit delimiters, and Dolby
    /// Vision's RPU (62) and enhancement layer (63), which only a DV display pipeline reads.
    fn dropped(self, ty: u8) -> bool {
        match self {
            Family::H264 => ty == 9,
            Family::Hevc => matches!(ty, 35 | 62 | 63),
        }
    }
}

/// The parameter sets, in the order the format description takes them: all distinct
/// SPS, PPS for H.264; all distinct VPS, SPS, PPS for HEVC. None unless every kind is there.
pub fn param_sets(f: Family, annexb: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut buckets: Vec<Vec<Vec<u8>>> = vec![Vec::new(); f.slots()];
    for (s, e) in split_annexb(annexb) {
        if s >= e {
            continue;
        }
        if let Some(i) = f.param_slot(f.nal_type(annexb[s])) {
            let nal = &annexb[s..e];
            if !buckets[i].iter().any(|b| b.as_slice() == nal) {
                buckets[i].push(nal.to_vec());
            }
        }
    }
    if buckets.iter().any(Vec::is_empty) {
        return None;
    }
    Some(buckets.into_iter().flatten().collect())
}

/// Converts one Annex B access unit into `out` (cleared first): every NAL unit but parameter
/// sets and the dropped kinds, each after its 4-byte big-endian length. Returns any parameter
/// sets carried by the access unit (even a partial update such as an in-band PPS).
pub fn to_length_prefixed(f: Family, annexb: &[u8], out: &mut Vec<u8>) -> Option<Vec<Vec<u8>>> {
    out.clear();
    let mut buckets: Vec<Vec<Vec<u8>>> = vec![Vec::new(); f.slots()];
    let mut any_set = false;
    for (s, e) in split_annexb(annexb) {
        if s >= e {
            continue;
        }
        let ty = f.nal_type(annexb[s]);
        if let Some(i) = f.param_slot(ty) {
            let nal = &annexb[s..e];
            if !buckets[i].iter().any(|b| b.as_slice() == nal) {
                buckets[i].push(nal.to_vec());
            }
            any_set = true;
            continue;
        }
        if f.dropped(ty) {
            continue;
        }
        let n = (e - s) as u32;
        out.extend_from_slice(&n.to_be_bytes());
        out.extend_from_slice(&annexb[s..e]);
    }
    if any_set {
        Some(buckets.into_iter().flatten().collect())
    } else {
        None
    }
}

/// Merges in-band parameter sets `delta` into `current` (replacing only the NAL kinds present
/// in `delta`), returning a complete parameter set list if every required kind is present.
pub fn merge_param_sets(
    f: Family,
    current: Option<&[Vec<u8>]>,
    delta: &[Vec<u8>],
) -> Option<Vec<Vec<u8>>> {
    let mut buckets: Vec<Vec<Vec<u8>>> = vec![Vec::new(); f.slots()];
    let mut delta_slots = vec![false; f.slots()];
    for nal in delta {
        if let Some(&first) = nal.first() {
            if let Some(i) = f.param_slot(f.nal_type(first)) {
                delta_slots[i] = true;
                if !buckets[i].iter().any(|b| b == nal) {
                    buckets[i].push(nal.clone());
                }
            }
        }
    }
    if let Some(cur) = current {
        for nal in cur {
            if let Some(&first) = nal.first() {
                if let Some(i) = f.param_slot(f.nal_type(first)) {
                    if !delta_slots[i] && !buckets[i].iter().any(|b| b == nal) {
                        buckets[i].push(nal.clone());
                    }
                }
            }
        }
    }
    if buckets.iter().any(Vec::is_empty) {
        return None;
    }
    Some(buckets.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for n in nals {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend_from_slice(n);
        }
        v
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
}
