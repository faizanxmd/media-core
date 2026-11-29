//! The NDK functions Core Player calls: MediaCodec, MediaFormat, ANativeWindow and the log.
//! Declared by hand (a few dozen symbols) rather than generated, so the binding has no build-time
//! dependencies beyond the NDK itself.

#![allow(non_camel_case_types, dead_code)]

use std::os::raw::{c_char, c_int, c_void};

pub type media_status_t = c_int;
pub const AMEDIA_OK: media_status_t = 0;

#[repr(C)]
pub struct AMediaCodec {
    _p: [u8; 0],
}
#[repr(C)]
pub struct AMediaFormat {
    _p: [u8; 0],
}
#[repr(C)]
pub struct ANativeWindow {
    _p: [u8; 0],
}
#[repr(C)]
pub struct AMediaCrypto {
    _p: [u8; 0],
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct AMediaCodecBufferInfo {
    pub offset: i32,
    pub size: i32,
    pub presentation_time_us: i64,
    pub flags: u32,
}

pub const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
#[allow(dead_code)]
pub const BUFFER_FLAG_KEY_FRAME: u32 = 1;
pub const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
pub const INFO_TRY_AGAIN_LATER: isize = -1;
pub const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
pub const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;

#[link(name = "mediandk")]
extern "C" {
    pub fn AMediaCodec_createCodecByName(name: *const c_char) -> *mut AMediaCodec;
    pub fn AMediaCodec_createDecoderByType(mime: *const c_char) -> *mut AMediaCodec;
    pub fn AMediaCodec_configure(
        codec: *mut AMediaCodec,
        format: *const AMediaFormat,
        surface: *mut ANativeWindow,
        crypto: *mut AMediaCrypto,
        flags: u32,
    ) -> media_status_t;
    pub fn AMediaCodec_start(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_stop(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_flush(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_delete(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_dequeueInputBuffer(codec: *mut AMediaCodec, timeout_us: i64) -> isize;
    pub fn AMediaCodec_getInputBuffer(
        codec: *mut AMediaCodec,
        idx: usize,
        out_size: *mut usize,
    ) -> *mut u8;
    pub fn AMediaCodec_queueInputBuffer(
        codec: *mut AMediaCodec,
        idx: usize,
        // off_t: 32 bits on 32-bit ARM, 64 on arm64. Declaring it i64 shifted every later
        // argument on 32-bit TVs, so each sample arrived as 0 bytes.
        offset: std::os::raw::c_long,
        size: usize,
        time_us: u64,
        flags: u32,
    ) -> media_status_t;
    pub fn AMediaCodec_dequeueOutputBuffer(
        codec: *mut AMediaCodec,
        info: *mut AMediaCodecBufferInfo,
        timeout_us: i64,
    ) -> isize;
    pub fn AMediaCodec_getOutputBuffer(
        codec: *mut AMediaCodec,
        idx: usize,
        out_size: *mut usize,
    ) -> *mut u8;
    pub fn AMediaCodec_getOutputFormat(codec: *mut AMediaCodec) -> *mut AMediaFormat;
    pub fn AMediaCodec_releaseOutputBuffer(
        codec: *mut AMediaCodec,
        idx: usize,
        render: bool,
    ) -> media_status_t;
    pub fn AMediaCodec_releaseOutputBufferAtTime(
        codec: *mut AMediaCodec,
        idx: usize,
        timestamp_ns: i64,
    ) -> media_status_t;
    pub fn AMediaCodec_getName(
        codec: *mut AMediaCodec,
        out_name: *mut *mut c_char,
    ) -> media_status_t;
    pub fn AMediaCodec_releaseName(codec: *mut AMediaCodec, name: *mut c_char);

    pub fn AMediaFormat_new() -> *mut AMediaFormat;
    pub fn AMediaFormat_delete(format: *mut AMediaFormat) -> media_status_t;
    pub fn AMediaFormat_setString(
        format: *mut AMediaFormat,
        name: *const c_char,
        value: *const c_char,
    );
    pub fn AMediaFormat_setInt32(format: *mut AMediaFormat, name: *const c_char, value: i32);
    pub fn AMediaFormat_setInt64(format: *mut AMediaFormat, name: *const c_char, value: i64);
    pub fn AMediaFormat_setFloat(format: *mut AMediaFormat, name: *const c_char, value: f32);
    pub fn AMediaFormat_setBuffer(
        format: *mut AMediaFormat,
        name: *const c_char,
        data: *const c_void,
        size: usize,
    );
    pub fn AMediaFormat_getInt32(
        format: *mut AMediaFormat,
        name: *const c_char,
        out: *mut i32,
    ) -> bool;
    pub fn AMediaFormat_toString(format: *mut AMediaFormat) -> *const c_char;
}

#[link(name = "android")]
extern "C" {
    pub fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut ANativeWindow;
    pub fn ANativeWindow_release(window: *mut ANativeWindow);
}

#[link(name = "log")]
extern "C" {
    pub fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

/// Writes to logcat under the tag "CorePlayer".
pub fn log(prio: c_int, msg: &str) {
    let tag = c"CorePlayer";
    let text = std::ffi::CString::new(msg.replace('\0', " ")).unwrap_or_default();
    // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call.
    unsafe {
        __android_log_write(prio, tag.as_ptr(), text.as_ptr());
    }
}

pub const LOG_INFO: c_int = 4;
pub const LOG_WARN: c_int = 5;
pub const LOG_ERROR: c_int = 6;
