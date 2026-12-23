//! Pictures a player would only throw away, left out after an exact seek.

use crate::playing::media::Media;
use shared::codec::RefCheck;
use shared::media::{Packet, TrackId};
use shared::Us;

/// Leaving out, after an exact seek, the pictures before its target that nothing refers to:
/// the player decodes them only to throw them away. Keyframes, reference pictures, sound and
/// subtitles all go, so the picture at the target comes out the same.
pub struct Thinning {
    track: TrackId,
    check: RefCheck,
    /// NAL length size of the track's packets (0: start codes).
    length_size: usize,
    until: Us,
}

impl Thinning {
    /// For an exact seek to `until` on `media` as it is selected now; None when its picture
    /// can't be thinned (no picture, or a codec whose pictures can't be told apart).
    pub fn new(media: &Media, until: Us) -> Option<Thinning> {
        let track = media.video_track()?;
        let t = media.manifest.info.track(track)?;
        let (check, length_size) = RefCheck::for_track(t)?;
        Some(Thinning {
            track,
            check,
            length_size,
            until,
        })
    }

    /// Whether nothing more can be left out: `p` is decoded at or after the target, and every
    /// later packet shows at or after it too.
    pub fn over(&self, p: &Packet) -> bool {
        p.track == self.track
            && (p.dts.unwrap_or(p.pts) >= self.until || p.pts >= self.until + Us::from_secs(5))
    }

    pub fn skips(&self, p: &Packet) -> bool {
        p.track == self.track
            && !p.key
            && p.pts < self.until
            && self.check.droppable_packet(&p.data, self.length_size)
    }
}
