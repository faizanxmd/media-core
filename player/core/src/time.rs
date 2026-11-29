//! Media time. Everything inside the player counts in microseconds, the unit MediaCodec
//! and AudioTrack use, so no conversions happen on the hot path.

use std::fmt;
use std::ops::{Add, AddAssign, Sub, SubAssign};

/// A point or span on the media timeline, in microseconds.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Us(pub i64);

impl Us {
    pub const ZERO: Us = Us(0);
    pub const MAX: Us = Us(i64::MAX);
    pub const MIN: Us = Us(i64::MIN);

    pub const fn from_ms(ms: i64) -> Us {
        Us(ms.saturating_mul(1000))
    }
    pub const fn from_secs(s: i64) -> Us {
        Us(s.saturating_mul(1_000_000))
    }
    pub fn from_secs_f64(s: f64) -> Us {
        Us((s * 1e6).round() as i64)
    }
    pub const fn ms(self) -> i64 {
        self.0 / 1000
    }
    pub fn secs_f64(self) -> f64 {
        self.0 as f64 / 1e6
    }
    /// Converts `ticks` counted in `1/den` of `num` seconds (a container time base) to microseconds,
    /// exactly for any real file; a damaged one's absurd values saturate (a time base of 0
    /// counts as 1).
    pub fn from_ticks(ticks: i64, num: u64, den: u64) -> Us {
        let v = (ticks as i128)
            .saturating_mul(num as i128)
            .saturating_mul(1_000_000)
            / den.max(1) as i128;
        Us(v.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    }
    pub fn abs(self) -> Us {
        Us(self.0.saturating_abs())
    }
}

impl Add for Us {
    type Output = Us;
    fn add(self, o: Us) -> Us {
        Us(self.0.saturating_add(o.0))
    }
}
impl Sub for Us {
    type Output = Us;
    fn sub(self, o: Us) -> Us {
        Us(self.0.saturating_sub(o.0))
    }
}
impl AddAssign for Us {
    fn add_assign(&mut self, o: Us) {
        *self = *self + o;
    }
}
impl SubAssign for Us {
    fn sub_assign(&mut self, o: Us) {
        *self = *self - o;
    }
}

impl fmt::Debug for Us {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// `1:02:03.456`, or `-0:00.040` for negative spans.
impl fmt::Display for Us {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Us::MAX {
            return f.write_str("∞");
        }
        let neg = self.0 < 0;
        let t = self.0.unsigned_abs();
        let ms = (t / 1000) % 1000;
        let s = (t / 1_000_000) % 60;
        let m = (t / 60_000_000) % 60;
        let h = t / 3_600_000_000;
        let sign = if neg { "-" } else { "" };
        if h > 0 {
            write!(f, "{sign}{h}:{m:02}:{s:02}.{ms:03}")
        } else {
            write!(f, "{sign}{m}:{s:02}.{ms:03}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_convert_exactly() {
        // Matroska's default scale: 1 tick = 1 ms.
        assert_eq!(
            Us::from_ticks(1500, 1_000_000, 1_000_000_000),
            Us(1_500_000)
        );
        // MP4 at 90 kHz.
        assert_eq!(Us::from_ticks(90_000, 1, 90_000), Us::from_secs(1));
    }

    #[test]
    fn absurd_times_saturate() {
        assert_eq!(Us::from_ticks(i64::MAX, u64::MAX, 1), Us::MAX);
        assert_eq!(Us::from_ticks(i64::MIN, u64::MAX, 1), Us::MIN);
        assert_eq!(Us::from_ticks(5, 1, 0), Us::from_secs(5));
        assert_eq!(Us::MIN.abs(), Us::MAX);
        assert_eq!(Us::from_secs(i64::MAX), Us::MAX);
    }

    #[test]
    fn prints_like_a_clock() {
        assert_eq!(Us(3_723_456_000).to_string(), "1:02:03.456");
        assert_eq!(Us(-40_000).to_string(), "-0:00.040");
    }
}
