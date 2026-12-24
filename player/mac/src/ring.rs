//! The sound between the player and CoreAudio: a bounded queue of 16-bit PCM the player writes
//! into and CoreAudio's render callback reads from, mixed down when the Mac has fewer speakers
//! than the film has channels.
//!
//! It also keeps the audio clock: each render says how many frames had been played before it
//! and the host time its first sample reaches the speakers, which is what `AudioOutput::played`
//! reports.

use shared::Us;
use std::collections::VecDeque;

/// The channels to send CoreAudio for `source` channels on a device with `device` channels:
/// the film's own layout when the device has room for it, 5.1 for 7.1 on a 5.1 system (the
/// back surrounds fold into the side ones), else stereo (or mono).
pub fn out_channels(source: u16, device: u16) -> u16 {
    let device = device.max(1);
    if source <= device {
        source.max(1)
    } else if source >= 8 && device >= 6 {
        6
    } else {
        device.min(2)
    }
}

/// -3 dB, the weight of centre and surround channels in a stereo downmix.
const MINUS_3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Mixes one frame of `inp` channels (FL FR FC LFE BL BR SL SR, the order core-engine sends)
/// into `out`'s channels. More output channels than input: copied, the rest silent (mono goes
/// to both sides). 7.1 into 5.1: the front four copied, each back surround folded into its
/// side surround at -3 dB. Fewer otherwise: a standard stereo downmix without LFE, scaled so
/// it can't clip.
pub fn mix(inp: &[i16], out: &mut [i16], volume: f32) {
    let sample = |v: f32| (v * volume).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    if out.len() >= inp.len() {
        if inp.len() == 1 && out.len() >= 2 {
            out[0] = sample(inp[0] as f32);
            out[1] = sample(inp[0] as f32);
            out[2..].fill(0);
            return;
        }
        for (o, i) in out.iter_mut().zip(inp) {
            *o = sample(*i as f32);
        }
        out[inp.len()..].fill(0);
        return;
    }
    let ch = |i: usize| inp.get(i).copied().unwrap_or(0) as f32;
    if inp.len() >= 8 && out.len() >= 6 {
        for (o, i) in out.iter_mut().zip(&inp[..4]) {
            *o = sample(*i as f32);
        }
        // Ls = BL + SL, Rs = BR + SR, each at -3 dB: one pair alone keeps nearly its level,
        // both at once sum in power; `sample` clamps the rare in-phase full-scale peak.
        out[4] = sample(MINUS_3DB * (ch(4) + ch(6)));
        out[5] = sample(MINUS_3DB * (ch(5) + ch(7)));
        out[6..].fill(0);
        return;
    }
    let (l, r) = match inp.len() {
        // FL FR FC (LFE) BL BR (SL SR)
        n if n >= 3 => {
            let mut l = ch(0) + MINUS_3DB * ch(2);
            let mut r = ch(1) + MINUS_3DB * ch(2);
            let mut weight = 1.0 + MINUS_3DB;
            for (li, ri) in [(4, 5), (6, 7)] {
                if n > ri {
                    l += MINUS_3DB * ch(li);
                    r += MINUS_3DB * ch(ri);
                    weight += MINUS_3DB;
                }
            }
            (l / weight, r / weight)
        }
        _ => (ch(0), ch(1)),
    };
    match out.len() {
        0 => {}
        1 => out[0] = sample((l + r) / 2.0),
        _ => {
            out[0] = sample(l);
            out[1] = sample(r);
            out[2..].fill(0);
        }
    }
}

pub struct Ring {
    data: VecDeque<u8>,
    cap: usize,
    in_ch: usize,
    out_ch: usize,
    rate: u32,
    /// Source frames handed to the device since the last flush.
    consumed: u64,
    /// (frames played before the last render, host ns its first sample is heard).
    last: Option<(u64, i64)>,
    volume: f32,
    frame: Vec<i16>,
}

impl Ring {
    /// Holds up to `cap` of `channels`-channel sound at `rate`, rendered as `out_ch` channels.
    pub fn new(rate: u32, channels: u16, out_ch: u16, cap: Us) -> Ring {
        let in_ch = channels.max(1) as usize;
        let frames = (cap.0.max(0) as u64 * rate.max(1) as u64 / 1_000_000).max(1024);
        let cap = frames as usize * in_ch * 2;
        Ring {
            // All of it now, so that a push never allocates while sound plays.
            data: VecDeque::with_capacity(cap),
            cap,
            in_ch,
            out_ch: out_ch.max(1) as usize,
            rate: rate.max(1),
            consumed: 0,
            last: None,
            volume: 1.0,
            frame: vec![0; in_ch],
        }
    }

    fn frame_bytes(&self) -> usize {
        self.in_ch * 2
    }

    /// Takes as many whole frames of `data` as fit; returns the bytes taken.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let fb = self.frame_bytes();
        let room = self.cap.saturating_sub(self.data.len());
        let n = data.len().min(room) / fb * fb;
        self.data.extend(&data[..n]);
        n
    }

    /// Written and not yet handed to the device.
    pub fn buffered(&self) -> Us {
        let frames = (self.data.len() / self.frame_bytes()) as i64;
        Us(frames * 1_000_000 / self.rate as i64)
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            1.0
        };
    }

    /// Fills `out` (interleaved, `out_ch` channels) for the device, silence where the queue
    /// runs dry; `host_ns` is when its first sample will be heard. Returns the frames of sound
    /// it held.
    pub fn render(&mut self, out: &mut [i16], host_ns: i64) -> usize {
        self.last = Some((self.consumed, host_ns));
        let real = (out.len() / self.out_ch).min(self.data.len() / self.frame_bytes());
        let (heard, silent) = out.split_at_mut(real * self.out_ch);
        let bytes = real * self.frame_bytes();
        // Whole frames, but the queue may wrap in the middle of one (even of one sample).
        let (a, b) = self.data.as_slices();
        let mut queued = a.iter().chain(b).copied();
        for o in heard.chunks_exact_mut(self.out_ch) {
            for s in &mut self.frame {
                let (lo, hi) = (queued.next(), queued.next());
                *s = i16::from_le_bytes([lo.unwrap_or(0), hi.unwrap_or(0)]);
            }
            mix(&self.frame, o, self.volume);
        }
        self.data.drain(..bytes);
        silent.fill(0);
        self.consumed += real as u64;
        real
    }

    /// Forgets the queue and the clock.
    pub fn flush(&mut self) {
        self.data.clear();
        self.consumed = 0;
        self.last = None;
    }

    /// How much had been heard at what host time, as of the last render.
    pub fn played(&self) -> Option<(Us, i64)> {
        self.last
            .map(|(frames, ns)| (Us(frames as i64 * 1_000_000 / self.rate as i64), ns))
    }
}

/// Converts a hardware latency expressed in device `frames` at `sample_rate` Hz into
/// nanoseconds, returning 0 if the rate is invalid or `frames` is 0.
pub fn frames_to_ns(frames: u64, sample_rate: f64) -> i64 {
    if frames == 0 || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return 0;
    }
    let ns = (frames as f64 * 1_000_000_000.0 / sample_rate).round();
    if !ns.is_finite() || ns <= 0.0 {
        0
    } else {
        ns.min(i64::MAX as f64) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(frames: &[&[i16]]) -> Vec<u8> {
        frames
            .iter()
            .flat_map(|f| f.iter().flat_map(|s| s.to_le_bytes()))
            .collect()
    }

    #[test]
    fn channels_for_the_device() {
        assert_eq!(out_channels(2, 2), 2);
        assert_eq!(out_channels(6, 2), 2);
        assert_eq!(out_channels(6, 8), 6);
        // 7.1 on a 5.1 system stays surround; on 7.1 it is untouched.
        assert_eq!(out_channels(8, 6), 6);
        assert_eq!(out_channels(8, 7), 6);
        assert_eq!(out_channels(8, 8), 8);
        assert_eq!(out_channels(8, 2), 2);
        assert_eq!(out_channels(7, 6), 2);
        assert_eq!(out_channels(1, 2), 1);
        assert_eq!(out_channels(2, 1), 1);
        assert_eq!(out_channels(2, 0), 1);
    }

    #[test]
    fn surround_folds_into_stereo_without_clipping() {
        let mut out = [0i16; 2];
        // Centre only: equal on both sides.
        mix(&[0, 0, 10_000, 0, 0, 0], &mut out, 1.0);
        assert_eq!(out[0], out[1]);
        assert!(out[0] > 0);
        // Everything at full scale stays in range; LFE is left out.
        mix(&[i16::MAX; 8], &mut out, 1.0);
        assert!(out[0] > 30_000);
        mix(&[0, 0, 0, i16::MAX, 0, 0], &mut out, 1.0);
        assert_eq!(out, [0, 0]);
        // Left surround goes left only.
        mix(&[0, 0, 0, 0, 8000, 0], &mut out, 1.0);
        assert!(out[0] > 0 && out[1] == 0);
    }

    #[test]
    fn seven_one_folds_into_five_one() {
        let mut out = [9i16; 6];
        // FL FR FC LFE BL BR SL SR
        mix(&[100, 200, 300, 400, 1000, 2000, 0, 0], &mut out, 1.0);
        let fold = |v: f32| (v * MINUS_3DB).round() as i16;
        // Fronts and LFE pass through; back surrounds land in the matching side surround.
        assert_eq!(out, [100, 200, 300, 400, fold(1000.0), fold(2000.0)]);
        // Side surrounds land there too, and left never leaks right.
        mix(&[0, 0, 0, 0, 0, 0, 3000, 0], &mut out, 1.0);
        assert_eq!(out, [0, 0, 0, 0, fold(3000.0), 0]);
        // Both pairs at full scale clamp instead of wrapping.
        mix(
            &[0, 0, 0, 0, i16::MAX, i16::MIN, i16::MAX, i16::MIN],
            &mut out,
            1.0,
        );
        assert_eq!(&out[4..], &[i16::MAX, i16::MIN]);
        // Volume applies to the fold as everywhere else.
        mix(&[0, 0, 0, 0, 1000, 0, 1000, 0], &mut out, 0.5);
        assert_eq!(out[4], (2000.0 * MINUS_3DB * 0.5f32).round() as i16);
    }

    #[test]
    fn seven_one_ring_renders_six_channels() {
        let mut r = Ring::new(1000, 8, out_channels(8, 6), Us::from_secs(1));
        r.push(&pcm(&[
            &[1, 2, 3, 4, 0, 0, 0, 0],
            &[5, 6, 7, 8, 0, 0, 0, 0],
        ]));
        let mut out = [0i16; 12];
        assert_eq!(r.render(&mut out, 0), 2);
        assert_eq!(out, [1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0]);
    }

    #[test]
    fn fewer_channels_in_than_out() {
        let mut out = [9i16; 4];
        mix(&[100, 200], &mut out, 1.0);
        assert_eq!(out, [100, 200, 0, 0]);
        mix(&[300], &mut out, 0.5);
        assert_eq!(out, [150, 150, 0, 0]);
        let mut mono = [0i16; 1];
        mix(&[100, 300], &mut mono, 1.0);
        assert_eq!(mono, [200]);
    }

    #[test]
    fn whole_frames_only_and_bounded() {
        // 1024 frames is the least it holds: 4096 bytes of stereo.
        let mut r = Ring::new(48_000, 2, 2, Us::ZERO);
        assert_eq!(r.push(&[0u8; 7]), 4);
        assert_eq!(r.push(&vec![0u8; 10_000]), 4092);
        assert_eq!(r.push(&[0u8; 4]), 0);
    }

    #[test]
    fn the_clock_follows_what_was_rendered() {
        let mut r = Ring::new(1000, 2, 2, Us::from_secs(1));
        assert_eq!(r.played(), None);
        r.push(&pcm(&[&[1, 2], &[3, 4], &[5, 6]]));
        assert_eq!(r.buffered(), Us::from_ms(3));
        let mut out = [0i16; 4];
        assert_eq!(r.render(&mut out, 100), 2);
        assert_eq!(out, [1, 2, 3, 4]);
        // Before this render nothing had been heard.
        assert_eq!(r.played(), Some((Us::ZERO, 100)));
        // The queue runs dry halfway: silence after the last frame.
        assert_eq!(r.render(&mut out, 200), 1);
        assert_eq!(out, [5, 6, 0, 0]);
        assert_eq!(r.played(), Some((Us::from_ms(2), 200)));
        r.render(&mut out, 300);
        assert_eq!(r.played(), Some((Us::from_ms(3), 300)));
        r.flush();
        assert_eq!(r.played(), None);
        assert_eq!(r.buffered(), Us::ZERO);
    }

    #[test]
    fn volume_scales_and_downmixes_at_render() {
        let mut r = Ring::new(1000, 6, 2, Us::from_secs(1));
        r.set_volume(0.5);
        r.push(&pcm(&[&[1000, 1000, 0, 0, 0, 0]]));
        let mut out = [0i16; 2];
        r.render(&mut out, 0);
        let full = (1000.0 / (1.0 + 2.0 * MINUS_3DB) * 0.5).round() as i16;
        assert_eq!(out, [full, full]);
        r.set_volume(f32::NAN);
        assert_eq!(r.volume, 1.0);
    }

    #[test]
    fn latency_frames_convert_to_nanoseconds() {
        // 4800 frames at 48 kHz = 100 ms.
        assert_eq!(frames_to_ns(4_800, 48_000.0), 100_000_000);
        // 441 frames at 44.1 kHz = 10 ms.
        assert_eq!(frames_to_ns(441, 44_100.0), 10_000_000);
        // Invalid or zero inputs clamp safely to 0.
        assert_eq!(frames_to_ns(0, 48_000.0), 0);
        assert_eq!(frames_to_ns(480, 0.0), 0);
        assert_eq!(frames_to_ns(480, -48_000.0), 0);
        assert_eq!(frames_to_ns(480, f64::NAN), 0);
        assert_eq!(frames_to_ns(480, f64::INFINITY), 0);
    }
}
