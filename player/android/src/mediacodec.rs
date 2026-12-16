//! A safe wrapper over one NDK MediaCodec, in synchronous mode. Each codec is driven by exactly
//! one lane thread, so no locking is needed here.

use crate::codec::{BufferInfo, Output, RawCodec};
use crate::format::{Spec, Value};
use crate::ndk::*;
use coreplayer::codec::DecoderConfig;
use coreplayer::{Error, Result};
use std::ffi::{CStr, CString};
use std::ptr;

#[link(name = "mediandk")]
extern "C" {
    // Introduced in NDK API 26 (matching minSdk 26).
    fn AMediaCodec_setParameters(
        codec: *mut AMediaCodec,
        params: *const AMediaFormat,
    ) -> media_status_t;
}

pub struct Codec {
    raw: *mut AMediaCodec,
    pub name: String,
    /// Output format snapshotted once on `INFO_OUTPUT_FORMAT_CHANGED`, deleted on next dequeue/flush/drop.
    output_format: Option<Format>,
}

// SAFETY: a MediaCodec may be used from any thread as long as calls are not concurrent; each
// Codec is owned and driven by a single lane thread.
unsafe impl Send for Codec {}

/// An owned AMediaFormat, deleted on drop.
pub struct Format(pub *mut AMediaFormat);

impl Drop for Format {
    fn drop(&mut self) {
        // getOutputFormat may answer null (a codec in a bad state): nothing to delete.
        if self.0.is_null() {
            return;
        }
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
        if self.0.is_null() {
            return None;
        }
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

    /// A real AMediaFormat holding `spec`.
    pub fn from_spec(spec: &Spec) -> Format {
        let f = Format::new();
        for (k, v) in &spec.entries {
            match v {
                Value::Str(s) => f.str(k, s),
                Value::Int(i) => f.int(k, *i),
                Value::Float(x) => f.float(k, *x),
                Value::Buf(b) => f.buf(k, b),
            }
        }
        f
    }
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
            output_format: None,
        };
        let format = Format::from_spec(&Spec::for_config(cfg));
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
            // AMediaCodec_getName needs API 28 and the app supports 26: name it by type.
            codec.name = cfg.mime.to_string();
        }
        Ok(codec)
    }
}

impl RawCodec for Codec {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn queue(&mut self, data: &[u8], pts_us: i64, flags: u32) -> Result<bool> {
        // SAFETY: valid codec; a negative index means no buffer (or an error).
        let idx = unsafe { AMediaCodec_dequeueInputBuffer(self.raw, 0) };
        let Some(idx) = crate::codec::input_slot(idx)? else {
            return Ok(false);
        };
        let mut cap = 0usize;
        // SAFETY: idx is a dequeued input buffer of this codec.
        let buf = unsafe { AMediaCodec_getInputBuffer(self.raw, idx, &mut cap) };
        if buf.is_null() || cap < data.len() {
            // Give the buffer back empty rather than leak it.
            // SAFETY: as above.
            unsafe { AMediaCodec_queueInputBuffer(self.raw, idx, 0, 0, pts_us.max(0) as u64, 0) };
            return Err(Error::platform(format!(
                "input of {} bytes does not fit the decoder's {cap}",
                data.len()
            )));
        }
        // SAFETY: buf has room for cap >= data.len() bytes and does not overlap data.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len()) };
        // SAFETY: queueing the buffer we filled.
        let st = unsafe {
            AMediaCodec_queueInputBuffer(self.raw, idx, 0, data.len(), pts_us.max(0) as u64, flags)
        };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!("queueInputBuffer failed ({st})")));
        }
        Ok(true)
    }

    fn dequeue(&mut self, timeout_us: i64) -> Result<Output> {
        // Release any previous format snapshot before polling for the next output.
        self.output_format = None;
        let mut info = AMediaCodecBufferInfo::default();
        // SAFETY: valid codec and out pointer.
        let idx = unsafe { AMediaCodec_dequeueOutputBuffer(self.raw, &mut info, timeout_us) };
        Ok(match idx {
            i if i >= 0 => Output::Buffer {
                index: i as usize,
                info: BufferInfo {
                    offset: info.offset,
                    size: info.size,
                    pts_us: info.presentation_time_us,
                    flags: info.flags,
                },
            },
            INFO_OUTPUT_FORMAT_CHANGED => {
                // Fetch the output format ONCE per format change; `output_int` reads all keys
                // from this single handle, and it is deleted once on the next dequeue/flush/drop.
                // SAFETY: valid codec; the returned format (maybe null) is deleted by Format's Drop.
                self.output_format = Some(Format(unsafe { AMediaCodec_getOutputFormat(self.raw) }));
                Output::FormatChanged
            }
            INFO_TRY_AGAIN_LATER | INFO_OUTPUT_BUFFERS_CHANGED => Output::None,
            e => return Err(Error::platform(format!("dequeueOutputBuffer failed ({e})"))),
        })
    }

    fn output_int(&self, key: &str) -> Option<i32> {
        if let Some(f) = &self.output_format {
            return f.get_int(key);
        }
        // Fallback when output_int is queried without a preceding INFO_OUTPUT_FORMAT_CHANGED.
        // SAFETY: valid codec; the returned format (maybe null) is ours to delete (Format's drop).
        Format(unsafe { AMediaCodec_getOutputFormat(self.raw) }).get_int(key)
    }

    fn output_bytes(&self, index: usize, info: &BufferInfo) -> Vec<u8> {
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

    fn release(&mut self, index: usize, render_at_ns: Option<i64>) -> Result<()> {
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

    fn flush(&mut self) -> Result<()> {
        self.output_format = None;
        // SAFETY: valid, started codec.
        let st = unsafe { AMediaCodec_flush(self.raw) };
        if st != AMEDIA_OK {
            return Err(Error::platform(format!("flush failed ({st})")));
        }
        Ok(())
    }
}

impl crate::decoders::CodecExt for Codec {
    fn set_hdr_static(&mut self, hdr_info: &[u8]) -> bool {
        let f = Format::new();
        if f.0.is_null() {
            return false;
        }
        f.buf("hdr-static-info", hdr_info);
        // SAFETY: self.raw is a started AMediaCodec and f.0 is a valid AMediaFormat.
        unsafe { AMediaCodec_setParameters(self.raw, f.0) == AMEDIA_OK }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        self.output_format = None;
        // SAFETY: stop then delete, once.
        unsafe {
            AMediaCodec_stop(self.raw);
            AMediaCodec_delete(self.raw);
        }
    }
}
