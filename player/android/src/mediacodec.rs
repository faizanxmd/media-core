//! A safe wrapper over one NDK MediaCodec, in synchronous mode. Each codec is driven by exactly
//! one lane thread, so no locking is needed here.

use crate::ndk::*;
use coreplayer::codec::DecoderConfig;
use coreplayer::{Error, Result};
use std::ffi::{CStr, CString};
use std::ptr;

pub struct Codec {
    raw: *mut AMediaCodec,
    pub name: String,
}

// SAFETY: a MediaCodec may be used from any thread as long as calls are not concurrent; each
// Codec is owned and driven by a single lane thread.
unsafe impl Send for Codec {}

/// An owned AMediaFormat, deleted on drop.
pub struct Format(pub *mut AMediaFormat);

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: the pointer came from AMediaFormat_new or getOutputFormat and is deleted once.
        unsafe { AMediaFormat_delete(self.0) };
    }
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

impl Format {
    pub fn new() -> Format {
        // SAFETY: returns a fresh format or null (checked by use; NDK never returns null here).
        Format(unsafe { AMediaFormat_new() })
    }
    pub fn str(&self, k: &str, v: &str) {
        let (k, v) = (c(k), c(v));
        // SAFETY: valid format and NUL-terminated strings; the format copies them.
        unsafe { AMediaFormat_setString(self.0, k.as_ptr(), v.as_ptr()) }
    }
    pub fn int(&self, k: &str, v: i32) {
        let k = c(k);
        // SAFETY: as above.
        unsafe { AMediaFormat_setInt32(self.0, k.as_ptr(), v) }
    }
    pub fn float(&self, k: &str, v: f32) {
        let k = c(k);
        // SAFETY: as above.
        unsafe { AMediaFormat_setFloat(self.0, k.as_ptr(), v) }
    }
    pub fn buf(&self, k: &str, v: &[u8]) {
        let k = c(k);
        // SAFETY: as above; the format copies the bytes.
        unsafe { AMediaFormat_setBuffer(self.0, k.as_ptr(), v.as_ptr().cast(), v.len()) }
    }
    pub fn get_int(&self, k: &str) -> Option<i32> {
        let k = c(k);
        let mut v = 0;
        // SAFETY: valid format, key and out pointer.
        unsafe { AMediaFormat_getInt32(self.0, k.as_ptr(), &mut v) }.then_some(v)
    }
    pub fn describe(&self) -> String {
        // SAFETY: toString returns a string owned by the format, valid until the next call.
        unsafe {
            let p = AMediaFormat_toString(self.0);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    /// The MediaFormat for a decoder config.
    pub fn for_config(cfg: &DecoderConfig) -> Format {
        let f = Format::new();
        f.str("mime", cfg.mime);
        for (i, csd) in cfg.csd.iter().enumerate() {
            f.buf(&format!("csd-{i}"), csd);
        }
        f.int("max-input-size", cfg.max_input as i32);
        if let Some(p) = cfg.profile {
            f.int("profile", p);
        }
        // No "level": ExoPlayer never sets one, and some vendor decoders read it more strictly
        // than the stream needs.
        // Real-time priority: the decoder must keep up with playback, not run as fast as it can.
        f.int("priority", 0);
        if let Some(v) = &cfg.video {
            f.int("width", v.width as i32);
            f.int("height", v.height as i32);
            // The largest picture to expect. Without it MediaTek's TV decoders report 0 x 0 and
            // fail to set up their display path.
            f.int("max-width", v.width.max(1920) as i32);
            f.int("max-height", v.height.max(1080) as i32);
            if let Some(fps) = v.fps {
                f.float("frame-rate", fps as f32);
                // How fast it will be asked to decode (ExoPlayer sets this too).
                f.float("operating-rate", fps as f32);
            }
            if v.color.transfer != 0 {
                // MediaFormat COLOR_* constants follow the same code points for these three.
                let standard = match v.color.matrix {
                    1 => 1,      // BT.709
                    9 | 10 => 6, // BT.2020
                    5 | 6 => 4,  // BT.601
                    _ => 0,
                };
                let transfer = match v.color.transfer {
                    16 => 6, // ST 2084 (PQ)
                    18 => 7, // HLG
                    1 | 6 | 14 | 15 => 3,
                    _ => 0,
                };
                if standard != 0 {
                    f.int("color-standard", standard);
                }
                if transfer != 0 {
                    f.int("color-transfer", transfer);
                }
                if v.color.range != 0 {
                    f.int("color-range", if v.color.range == 2 { 1 } else { 2 });
                }
            }
            if let Some(h) = &v.hdr {
                f.buf("hdr-static-info", &hdr_static_info(h));
            }
        }
        if let Some(a) = &cfg.audio {
            f.int("sample-rate", a.sample_rate as i32);
            f.int("channel-count", a.channels as i32);
        }
        f
    }
}

/// The 25-byte HDR static info blob MediaFormat takes (CTA-861.3 type 1, little-endian).
fn hdr_static_info(h: &coreplayer::media::HdrStatic) -> Vec<u8> {
    let mut v = vec![0u8];
    let chroma = |x: f32| ((x * 50_000.0).round() as u16).to_le_bytes();
    // Order: R, G, B primaries, white point.
    for (x, y) in h.primaries.iter().chain(std::iter::once(&h.white)) {
        v.extend_from_slice(&chroma(*x));
        v.extend_from_slice(&chroma(*y));
    }
    v.extend_from_slice(&(h.max_luminance.round() as u16).to_le_bytes());
    v.extend_from_slice(&((h.min_luminance * 10_000.0).round() as u16).to_le_bytes());
    v.extend_from_slice(&h.max_cll.to_le_bytes());
    v.extend_from_slice(&h.max_fall.to_le_bytes());
    v
}

pub enum Output {
    Buffer {
        index: usize,
        info: AMediaCodecBufferInfo,
    },
    FormatChanged,
    None,
}

impl Codec {
    /// Creates and configures a decoder by name (or by type when `name` is empty) and starts it.
    pub fn open(name: &str, cfg: &DecoderConfig, window: *mut ANativeWindow) -> Result<Codec> {
        let raw = if name.is_empty() {
            let m = c(cfg.mime);
            // SAFETY: valid NUL-terminated MIME type.
            unsafe { AMediaCodec_createDecoderByType(m.as_ptr()) }
        } else {
            let n = c(name);
            // SAFETY: valid NUL-terminated codec name.
            unsafe { AMediaCodec_createCodecByName(n.as_ptr()) }
        };
        if raw.is_null() {
            return Err(Error::platform(format!(
                "no decoder {name:?} for {}",
                cfg.mime
            )));
        }
        let mut codec = Codec {
            raw,
            name: name.to_string(),
        };
        let format = Format::for_config(cfg);
        // SAFETY: codec and format are valid; window is either null or a live ANativeWindow.
        let st = unsafe { AMediaCodec_configure(raw, format.0, window, ptr::null_mut(), 0) };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!(
                "configure {name} failed ({st}) for {}",
                format.describe()
            )));
        }
        // SAFETY: configured codec.
        let st = unsafe { AMediaCodec_start(raw) };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!("start {name} failed ({st})")));
        }
        if codec.name.is_empty() {
            codec.name = codec.query_name().unwrap_or_else(|| cfg.mime.to_string());
        }
        Ok(codec)
    }

    fn query_name(&self) -> Option<String> {
        let mut p: *mut std::os::raw::c_char = ptr::null_mut();
        // SAFETY: getName writes a string we release with releaseName (API 28+).
        unsafe {
            if AMediaCodec_getName(self.raw, &mut p) != AMEDIA_OK || p.is_null() {
                return None;
            }
            let s = CStr::from_ptr(p).to_string_lossy().into_owned();
            AMediaCodec_releaseName(self.raw, p);
            Some(s)
        }
    }

    /// Copies `data` into a free input buffer and queues it. `Ok(false)` when none is free.
    pub fn queue(&mut self, data: &[u8], pts_us: i64, flags: u32) -> Result<bool> {
        // SAFETY: valid codec; a negative index means no buffer.
        let idx = unsafe { AMediaCodec_dequeueInputBuffer(self.raw, 0) };
        if idx < 0 {
            return Ok(false);
        }
        let mut cap = 0usize;
        // SAFETY: idx is a dequeued input buffer of this codec.
        let buf = unsafe { AMediaCodec_getInputBuffer(self.raw, idx as usize, &mut cap) };
        if buf.is_null() || cap < data.len() {
            // Give the buffer back empty rather than leak it.
            // SAFETY: as above.
            unsafe {
                AMediaCodec_queueInputBuffer(self.raw, idx as usize, 0, 0, pts_us.max(0) as u64, 0)
            };
            return Err(Error::platform(format!(
                "input of {} bytes does not fit the decoder's {cap}",
                data.len()
            )));
        }
        // SAFETY: buf has room for cap >= data.len() bytes and does not overlap data.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };
        // SAFETY: queueing the buffer we filled.
        let st = unsafe {
            AMediaCodec_queueInputBuffer(
                self.raw,
                idx as usize,
                0,
                data.len(),
                pts_us.max(0) as u64,
                flags,
            )
        };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!("queueInputBuffer failed ({st})")));
        }
        Ok(true)
    }

    pub fn dequeue(&mut self, timeout_us: i64) -> Result<Output> {
        let mut info = AMediaCodecBufferInfo::default();
        // SAFETY: valid codec and out pointer.
        let idx = unsafe { AMediaCodec_dequeueOutputBuffer(self.raw, &mut info, timeout_us) };
        Ok(match idx {
            i if i >= 0 => Output::Buffer {
                index: i as usize,
                info,
            },
            INFO_OUTPUT_FORMAT_CHANGED => Output::FormatChanged,
            INFO_TRY_AGAIN_LATER | INFO_OUTPUT_BUFFERS_CHANGED => Output::None,
            e => return Err(Error::platform(format!("dequeueOutputBuffer failed ({e})"))),
        })
    }

    pub fn output_format(&self) -> Format {
        // SAFETY: valid codec; the returned format is ours to delete.
        Format(unsafe { AMediaCodec_getOutputFormat(self.raw) })
    }

    /// Bytes of output buffer `index` (audio).
    pub fn output_bytes(&self, index: usize, info: &AMediaCodecBufferInfo) -> Vec<u8> {
        let mut cap = 0usize;
        // SAFETY: index is a dequeued output buffer; we read within offset..offset+size <= cap.
        unsafe {
            let p = AMediaCodec_getOutputBuffer(self.raw, index, &mut cap);
            let (off, len) = (info.offset.max(0) as usize, info.size.max(0) as usize);
            if p.is_null() || off + len > cap {
                return Vec::new();
            }
            std::slice::from_raw_parts(p.add(off), len).to_vec()
        }
    }

    pub fn release(&mut self, index: usize, render_at_ns: Option<i64>) -> Result<()> {
        // SAFETY: index is an output buffer this codec handed out and not yet released.
        let st = unsafe {
            match render_at_ns {
                Some(ns) => AMediaCodec_releaseOutputBufferAtTime(self.raw, index, ns),
                None => AMediaCodec_releaseOutputBuffer(self.raw, index, false),
            }
        };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!(
                "releaseOutputBuffer failed ({st})"
            )));
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        // SAFETY: valid, started codec.
        let st = unsafe { AMediaCodec_flush(self.raw) };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!("flush failed ({st})")));
        }
        Ok(())
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: stop then delete, once.
        unsafe {
            AMediaCodec_stop(self.raw);
            AMediaCodec_delete(self.raw);
        }
    }
}
