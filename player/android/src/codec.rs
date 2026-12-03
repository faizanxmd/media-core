//! What the decoders need from one MediaCodec, as a trait: the NDK implements it on the TV
//! (`mediacodec`), and a strict fake does in tests, so the decoders' handling of MediaCodec's
//! traps is tested without a device.

use coreplayer::Result;

pub const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
pub const BUFFER_FLAG_END_OF_STREAM: u32 = 4;

/// One output buffer's description (AMediaCodecBufferInfo).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferInfo {
    pub offset: i32,
    pub size: i32,
    pub pts_us: i64,
    pub flags: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    Buffer { index: usize, info: BufferInfo },
    FormatChanged,
    None,
}

pub trait RawCodec: Send {
    fn name(&self) -> String;
    /// Copies `data` into a free input buffer and queues it. `Ok(false)` when none is free.
    fn queue(&mut self, data: &[u8], pts_us: i64, flags: u32) -> Result<bool>;
    fn dequeue(&mut self, timeout_us: i64) -> Result<Output>;
    /// An integer from the current output format.
    fn output_int(&self, key: &str) -> Option<i32>;
    /// The bytes of output buffer `index` (audio).
    fn output_bytes(&self, index: usize, info: &BufferInfo) -> Vec<u8>;
    /// Gives an output buffer back, shown at `render_at_ns` (video) or not at all.
    fn release(&mut self, index: usize, render_at_ns: Option<i64>) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

/// What `AMediaCodec_dequeueInputBuffer` answered: a free buffer's index, none free for now
/// (-1, `INFO_TRY_AGAIN_LATER`), or a codec error (any other negative).
pub fn input_slot(idx: isize) -> Result<Option<usize>> {
    match idx {
        i if i >= 0 => Ok(Some(i as usize)),
        -1 => Ok(None),
        e => Err(coreplayer::Error::platform(format!(
            "dequeueInputBuffer failed ({e})"
        ))),
    }
}

/// A line in the device log (logcat, tag CorePlayer); nothing off Android.
pub fn log(line: &str) {
    #[cfg(target_os = "android")]
    crate::ndk::log(crate::ndk::LOG_INFO, line);
    #[cfg(not(target_os = "android"))]
    let _ = line;
}

/// A strict stand-in for a MediaCodec, with the traps real ones have: it forgets the setup
/// bytes (csd) on flush and then outputs nothing until they're queued again, drops pictures
/// timed at zero or before, has few input and output buffers, refuses an output index it
/// didn't hand out, and may put the last picture in the end-of-stream buffer.
#[cfg(test)]
pub mod fake {
    use super::*;
    use coreplayer::Error;
    use std::collections::{HashMap, VecDeque};

    struct In {
        data: Vec<u8>,
        pts_us: i64,
        flags: u32,
    }

    pub struct Fake {
        pub inputs: usize,
        pub input_bytes: usize,
        /// Integers of the output format ("width", "crop-left", …).
        pub format: Vec<(&'static str, i32)>,
        pub eos_carries_frame: bool,
        /// Codec flushes so far.
        pub flushes: usize,
        /// Pictures the decoder swallowed: without setup bytes, or timed at zero or before.
        pub swallowed: usize,
        /// Every buffer queued, as (flags, pts), in order.
        pub log: Vec<(u32, i64)>,
        needs_csd: bool,
        primed: bool,
        announced: bool,
        pending: VecDeque<In>,
        free: Vec<usize>,
        held: HashMap<usize, Vec<u8>>,
    }

    impl Fake {
        /// Configured with setup bytes (`csd`) or without.
        pub fn new(csd: bool) -> Fake {
            Fake {
                inputs: 4,
                input_bytes: 1 << 16,
                format: vec![("width", 1920), ("height", 1080)],
                eos_carries_frame: false,
                flushes: 0,
                swallowed: 0,
                log: Vec::new(),
                needs_csd: csd,
                primed: true,
                announced: false,
                pending: VecDeque::new(),
                free: vec![2, 1, 0],
                held: HashMap::new(),
            }
        }

        fn hand_out(&mut self, data: Vec<u8>, pts_us: i64, flags: u32) -> Output {
            let index = self.free.pop().expect("checked free");
            let size = data.len() as i32;
            self.held.insert(index, data);
            Output::Buffer {
                index,
                info: BufferInfo {
                    offset: 0,
                    size,
                    pts_us,
                    flags,
                },
            }
        }
    }

    impl RawCodec for Fake {
        fn name(&self) -> String {
            "fake".into()
        }
        fn queue(&mut self, data: &[u8], pts_us: i64, flags: u32) -> Result<bool> {
            if self.pending.len() >= self.inputs {
                return Ok(false);
            }
            if data.len() > self.input_bytes {
                return Err(Error::platform("input too big"));
            }
            self.log.push((flags, pts_us));
            self.pending.push_back(In {
                data: data.to_vec(),
                pts_us,
                flags,
            });
            Ok(true)
        }
        fn dequeue(&mut self, _timeout_us: i64) -> Result<Output> {
            while let Some(i) = self.pending.front() {
                if i.flags & BUFFER_FLAG_CODEC_CONFIG != 0 {
                    self.primed = true;
                    self.pending.pop_front();
                    continue;
                }
                let eos = i.flags & BUFFER_FLAG_END_OF_STREAM != 0;
                if !eos && ((self.needs_csd && !self.primed) || i.pts_us <= 0) {
                    self.swallowed += 1;
                    self.pending.pop_front();
                    continue;
                }
                if !self.announced {
                    self.announced = true;
                    return Ok(Output::FormatChanged);
                }
                if self.free.is_empty() {
                    return Ok(Output::None);
                }
                let i = self.pending.pop_front().expect("front");
                if eos {
                    return Ok(self.hand_out(Vec::new(), 0, BUFFER_FLAG_END_OF_STREAM));
                }
                let merge = self.eos_carries_frame
                    && self
                        .pending
                        .front()
                        .is_some_and(|n| n.flags & BUFFER_FLAG_END_OF_STREAM != 0);
                if merge {
                    self.pending.pop_front();
                }
                let flags = if merge { BUFFER_FLAG_END_OF_STREAM } else { 0 };
                return Ok(self.hand_out(i.data, i.pts_us, flags));
            }
            Ok(Output::None)
        }
        fn output_int(&self, key: &str) -> Option<i32> {
            self.format.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        }
        fn output_bytes(&self, index: usize, info: &BufferInfo) -> Vec<u8> {
            let d = &self.held[&index];
            d[info.offset as usize..(info.offset + info.size) as usize].to_vec()
        }
        fn release(&mut self, index: usize, _render_at_ns: Option<i64>) -> Result<()> {
            if self.held.remove(&index).is_none() {
                return Err(Error::platform(format!("bad output index {index}")));
            }
            self.free.push(index);
            Ok(())
        }
        fn flush(&mut self) -> Result<()> {
            self.flushes += 1;
            self.pending.clear();
            self.free.extend(self.held.drain().map(|(i, _)| i));
            // What real decoders do: the setup bytes given at configure time are gone.
            self.primed = false;
            Ok(())
        }
    }
}

#[cfg(test)]
mod slot_tests {
    use super::input_slot;

    #[test]
    fn a_codec_error_on_input_is_an_error_not_a_full_codec() {
        assert_eq!(input_slot(3).unwrap(), Some(3));
        assert_eq!(input_slot(-1).unwrap(), None);
        // AMEDIA_ERROR_UNKNOWN, and the codec's own errors: not "try again later" forever.
        assert!(input_slot(-10000).is_err());
        assert!(input_slot(-2).is_err());
    }
}
