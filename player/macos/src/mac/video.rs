//! The engine's `VideoDecoder` on VideoToolbox.
//!
//! Pictures are decoded asynchronously and come back on VideoToolbox's thread into a queue
//! the engine takes them from. Each picture is kept under an index until the engine shows it
//! (`release` with a time: the app gets the CVPixelBuffer and the host time to show it at) or
//! drops it. A flush bumps a generation, so pictures still in flight from before it are thrown
//! away when they arrive.

use super::sys::*;
use crate::annexb::{self, Family, InFlight};
use crate::sink::Sink;
use crate::slots::Slots;
use coreplayer::codec::DecoderConfig;
use coreplayer::media::{Color, HdrStatic};
use coreplayer::platform::{VideoDecoder, VideoOut};
use coreplayer::{Error, Result, Us};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Pictures buffered in PTS order before releasing the earliest one.
/// VideoToolbox delivers decoded frames in decode order (I, P, B, B...), not presentation
/// order; holding 6 frames guarantees monotonic PTS output for H.264/HEVC B-frame pyramids
/// (~15 ms extra latency on Apple Silicon). Not lower: x265's slower presets use 8-B
/// pyramids that reorder 4 deep, which 4 would show out of order. The first picture after
/// an open or a seek skips this wait (see `VtDecoder::lead`), so the depth never delays a start.
const REORDER_DEPTH: usize = 6;
/// If no new packet has been queued for this long and nothing is in flight (single-frame
/// scrub or a short pause), flush whatever is in the reorder buffer. Well above normal
/// 24 fps frame intervals (41.7 ms) and Wi-Fi jitter so future P-frames never flush early.
const REORDER_IDLE: Duration = Duration::from_millis(300);
/// Decode errors in a row before the decoder reports itself broken (the engine replaces it).
const MAX_ERRORS: u32 = 30;

/// A decoded picture: one CVPixelBuffer reference, released on drop.
struct Picture {
    buffer: Owned,
    pts: i64,
}

#[derive(Default)]
struct Queue {
    ready: VecDeque<Picture>,
    in_flight: InFlight,
    errors: u32,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.q.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// VideoToolbox's callback: `refcon` is the decoder's `Shared`, `frame_refcon` the unique
/// sequence token assigned in `Queue::in_flight`.
extern "C" fn on_output(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    flags: u32,
    image: CVImageBufferRef,
    pts: CMTime,
    _duration: CMTime,
) {
    // SAFETY: refcon is the Arc<Shared> the decoder holds until its session is invalidated,
    // after which no callback comes.
    let shared = unsafe { &*(refcon as *const Shared) };
    let token = frame_refcon as usize as u64;
    let mut q = shared.lock();
    // Only this generation's pending pictures count: a flush advances the generation without
    // waiting for old ones, which are dropped here as they land.
    if q.in_flight.complete(token) == Some(true) {
        if status != 0 || image.is_null() {
            if flags & kVTDecodeInfo_FrameDropped == 0 {
                q.errors += 1;
            }
        } else if let Some(pts) = pts.as_micros() {
            q.errors = 0;
            // SAFETY: a valid image buffer for the call; we keep our own reference.
            let buffer = Owned(unsafe { CFRetain(image) });
            // Insert in presentation (PTS) order: VideoToolbox callbacks arrive in decode order.
            let pos = q.ready.partition_point(|p| p.pts <= pts);
            q.ready.insert(pos, Picture { buffer, pts });
        }
    }
    drop(q);
    shared.cv.notify_all();
}

/// Builds the CoreMedia format-description extension dictionary for HEVC colour space,
/// dynamic range, mastering display colour volume (SMPTE ST 2086), and content light level.
fn hevc_extensions(params: &[Vec<u8>], base_color: Color, hdr: Option<HdrStatic>) -> Option<Owned> {
    let mut color = base_color;
    for nal in params {
        if let Some(c) = coreplayer::codec::nal::hevc_sps_color(nal) {
            coreplayer::codec::nal::merge_color(&mut color, c);
            break;
        }
    }
    let mut owned_data: Vec<Owned> = Vec::new();
    let mut pairs: Vec<(CFStringRef, CFTypeRef)> = Vec::new();
    // SAFETY: CoreMedia, CoreVideo and CoreFoundation extern statics are valid CF objects
    // for the life of the process.
    unsafe {
        let primaries = match color.primaries {
            1 => Some(kCVImageBufferColorPrimaries_ITU_R_709_2),
            6 => Some(kCVImageBufferColorPrimaries_SMPTE_C),
            9 => Some(kCVImageBufferColorPrimaries_ITU_R_2020),
            12 => Some(kCVImageBufferColorPrimaries_P3_D65),
            _ => None,
        };
        if let Some(v) = primaries {
            pairs.push((kCMFormatDescriptionExtension_ColorPrimaries, v));
        }
        let transfer = match color.transfer {
            1 | 6 | 14 | 15 => Some(kCVImageBufferTransferFunction_ITU_R_709_2),
            16 => Some(kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ),
            18 => Some(kCVImageBufferTransferFunction_ITU_R_2100_HLG),
            _ => None,
        };
        if let Some(v) = transfer {
            pairs.push((kCMFormatDescriptionExtension_TransferFunction, v));
        }
        let matrix = match color.matrix {
            1 => Some(kCVImageBufferYCbCrMatrix_ITU_R_709_2),
            5 | 6 => Some(kCVImageBufferYCbCrMatrix_ITU_R_601_4),
            9 => Some(kCVImageBufferYCbCrMatrix_ITU_R_2020),
            _ => None,
        };
        if let Some(v) = matrix {
            pairs.push((kCMFormatDescriptionExtension_YCbCrMatrix, v));
        }
        match color.range {
            1 => pairs.push((
                kCMFormatDescriptionExtension_FullRangeVideo,
                kCFBooleanFalse,
            )),
            2 => pairs.push((kCMFormatDescriptionExtension_FullRangeVideo, kCFBooleanTrue)),
            _ => {}
        }
        if let Some(h) = hdr {
            if let Some(mdcv) = annexb::hdr10_mastering_display(&h) {
                let d = data(&mdcv);
                if !d.ptr().is_null() {
                    pairs.push((
                        kCMFormatDescriptionExtension_MasteringDisplayColorVolume,
                        d.ptr(),
                    ));
                    owned_data.push(d);
                }
            }
            if let Some(clli) = annexb::hdr10_content_light_level(&h) {
                let d = data(&clli);
                if !d.ptr().is_null() {
                    pairs.push((kCMFormatDescriptionExtension_ContentLightLevelInfo, d.ptr()));
                    owned_data.push(d);
                }
            }
        }
    }
    if pairs.is_empty() {
        return None;
    }
    let ext = dict(&pairs);
    drop(owned_data);
    (!ext.ptr().is_null()).then_some(ext)
}

fn make_format_description(
    family: Family,
    params: &[Vec<u8>],
    color: Color,
    hdr: Option<HdrStatic>,
) -> Result<Owned> {
    let ptrs: Vec<*const u8> = params.iter().map(|p| p.as_ptr()).collect();
    let sizes: Vec<usize> = params.iter().map(Vec::len).collect();
    let ext = (family == Family::Hevc)
        .then(|| hevc_extensions(params, color, hdr))
        .flatten();
    let mut format: CMFormatDescriptionRef = std::ptr::null();
    // SAFETY: arrays of `params.len()` parameter sets and optional `ext` dictionary, each valid
    // for the duration of the call.
    let st = unsafe {
        match family {
            Family::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                std::ptr::null(),
                params.len(),
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut format,
            ),
            Family::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                std::ptr::null(),
                params.len(),
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                ext.as_ref().map_or(std::ptr::null(), Owned::ptr),
                &mut format,
            ),
        }
    };
    if st != 0 || format.is_null() {
        return Err(Error::platform(format!(
            "VideoToolbox: format description failed ({st})"
        )));
    }
    Ok(Owned(format))
}

/// A VideoToolbox session and the format description it was made for.
struct Session {
    session: VTDecompressionSessionRef,
    format: Owned,
}

// SAFETY: a VTDecompressionSession may be used from any thread, one call at a time; the
// decoder that owns it is used by one thread at a time.
unsafe impl Send for Session {}

impl Session {
    fn open_with_format(format: Owned, ten_bit: bool, shared: &Arc<Shared>) -> Result<Session> {
        let pixel_format = number(if ten_bit {
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        });
        let surface = dict(&[]);
        // SAFETY: CoreVideo and VideoToolbox key constants and kCFBooleanTrue are valid CF
        // objects for the life of the process.
        let (attrs, spec) = unsafe {
            (
                dict(&[
                    (kCVPixelBufferPixelFormatTypeKey, pixel_format.ptr()),
                    (kCVPixelBufferIOSurfacePropertiesKey, surface.ptr()),
                    (kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue),
                ]),
                dict(&[(
                    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
                    kCFBooleanTrue,
                )]),
            )
        };
        let record = VTDecompressionOutputCallbackRecord {
            callback: on_output,
            refcon: Arc::as_ptr(shared) as *mut c_void,
        };
        let mut session: VTDecompressionSessionRef = std::ptr::null_mut();
        // SAFETY: valid format and dictionaries; `record` is copied by the call; the refcon
        // outlives the session (see `Drop for VtDecoder`).
        let st = unsafe {
            VTDecompressionSessionCreate(
                std::ptr::null(),
                format.ptr(),
                spec.ptr(),
                attrs.ptr(),
                &record,
                &mut session,
            )
        };
        if st != 0 || session.is_null() {
            return Err(Error::platform(format!(
                "VideoToolbox: no decoder session ({st})"
            )));
        }
        Ok(Session { session, format })
    }

    fn format(&self) -> CMFormatDescriptionRef {
        self.format.ptr()
    }

    fn can_accept(&self, format: CMFormatDescriptionRef) -> bool {
        // SAFETY: live session and valid format description.
        unsafe { VTDecompressionSessionCanAcceptFormatDescription(self.session, format) != 0 }
    }

    fn set_format(&mut self, format: Owned) {
        self.format = format;
    }

    /// Waits for every picture in flight (delayed ones included) to come out.
    fn drain(&self) {
        // SAFETY: a live session.
        unsafe { VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: a live session, invalidated and released once; nothing calls back after.
        unsafe {
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            VTDecompressionSessionInvalidate(self.session);
            CFRelease(self.session as CFTypeRef);
        }
    }
}

pub struct VtDecoder {
    family: Family,
    ten_bit: bool,
    color: Color,
    hdr: Option<HdrStatic>,
    label: String,
    shared: Arc<Shared>,
    session: Option<Session>,
    params: Option<Vec<Vec<u8>>>,
    /// Incompatible mid-GOP parameter sets deferred until the next IRAP/IDR keyframe.
    pending_params: Option<Vec<Vec<u8>>>,
    sink: Arc<Sink>,
    shown: Slots<Picture>,
    size: Option<(u32, u32)>,
    max_frames: usize,
    ended: bool,
    end_sent: bool,
    last_queue: Instant,
    buf: Vec<u8>,
    /// True from an open or a flush until the first picture is sent to VideoToolbox.
    fresh: bool,
    /// The PTS of the keyframe that started this run, until it is shown. It goes out at once
    /// instead of waiting for `REORDER_DEPTH` pictures behind it.
    lead: Option<i64>,
    /// Highest PTS emitted since open/flush, used to drop open-GOP leading frames behind `lead`.
    last_emitted_pts: Option<i64>,
}

impl VtDecoder {
    pub fn open(cfg: &DecoderConfig, sink: Arc<Sink>) -> Result<VtDecoder> {
        let family = Family::of(cfg.mime)
            .ok_or_else(|| Error::unsupported(format!("VideoToolbox: {}", cfg.mime)))?;
        let csd: Vec<u8> = cfg.csd.concat();
        let params = annexb::param_sets(family, &csd);
        let ten_bit = annexb::hevc_ten_bit(cfg, params.as_deref());
        let color = cfg.video.as_ref().map_or_default(|v| v.color);
        let hdr = cfg.video.as_ref().and_then(|v| v.hdr);
        let max_frames = cfg.video.as_ref().map_or(annexb::MAX_FRAMES_HD, |v| {
            annexb::frame_cap(v.width, v.height)
        });
        let shared = Arc::new(Shared {
            q: Mutex::new(Queue::default()),
            cv: Condvar::new(),
        });
        let session = match &params {
            Some(p) => {
                let format = make_format_description(family, p, color, hdr)?;
                Some(Session::open_with_format(format, ten_bit, &shared)?)
            }
            // No setup bytes: the session is made from the first picture that carries them.
            None => None,
        };
        Ok(VtDecoder {
            family,
            ten_bit,
            color,
            hdr,
            label: cfg.label.clone(),
            shared,
            session,
            params,
            pending_params: None,
            sink,
            shown: Slots::default(),
            size: None,
            max_frames,
            ended: false,
            end_sent: false,
            last_queue: Instant::now(),
            buf: Vec::with_capacity(cfg.max_input.min(8 << 20)),
            fresh: true,
            lead: None,
            last_emitted_pts: None,
        })
    }

    /// A new session for `params` (a resolution change, session loss, or the first ones).
    fn reopen(&mut self, params: Vec<Vec<u8>>) -> Result<()> {
        let format = make_format_description(self.family, &params, self.color, self.hdr)?;
        self.reopen_with_format(params, format)
    }

    fn reopen_with_format(&mut self, params: Vec<Vec<u8>>, format: Owned) -> Result<()> {
        if let Some(s) = self.session.take() {
            s.drain();
        }
        self.session = Some(Session::open_with_format(
            format,
            self.ten_bit,
            &self.shared,
        )?);
        self.params = Some(params);
        Ok(())
    }

    /// Applies updated parameter sets without disturbing a live session whenever VideoToolbox
    /// can accept the new format description, and defers incompatible rebuilds until an IRAP/IDR.
    fn apply_params(&mut self, merged: Vec<Vec<u8>>, is_irap: bool) -> Result<()> {
        let new_ten_bit = self.ten_bit
            || (self.family == Family::Hevc
                && annexb::hevc_bit_depth(&merged).is_some_and(|b| b > 8));
        let format = match make_format_description(self.family, &merged, self.color, self.hdr) {
            Ok(f) => f,
            Err(e) => {
                if self.session.is_none() {
                    return Err(e);
                }
                coreplayer_log(&format!(
                    "VideoToolbox: ignoring bad in-band parameter sets: {e}"
                ));
                return Ok(());
            }
        };
        if let Some(s) = &mut self.session {
            if new_ten_bit == self.ten_bit && s.can_accept(format.ptr()) {
                s.set_format(format);
                self.params = Some(merged);
                self.pending_params = None;
                return Ok(());
            }
            if !is_irap {
                // Mid-GOP incompatible change: wait for the next IRAP/IDR instead of tearing
                // down the reference-picture buffer mid-GOP.
                self.pending_params = Some(merged);
                return Ok(());
            }
        }
        self.ten_bit = new_ten_bit;
        self.pending_params = None;
        self.reopen_with_format(merged, format)
    }

    fn decode(&mut self, pts: Us) -> Result<OSStatus> {
        let Some(s) = &self.session else {
            return Ok(0);
        };
        let len = self.buf.len();
        let mut block: CMBlockBufferRef = std::ptr::null_mut();
        // SAFETY: CoreMedia allocates `len` bytes now (AssureMemoryNow), then we copy into it.
        let st = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(),
                std::ptr::null_mut(),
                len,
                std::ptr::null(),
                std::ptr::null(),
                0,
                len,
                kCMBlockBufferAssureMemoryNowFlag,
                &mut block,
            )
        };
        if st != 0 || block.is_null() {
            return Err(Error::platform(format!(
                "CoreMedia: no block buffer ({st})"
            )));
        }
        let block = Owned(block as CFTypeRef);
        // SAFETY: `len` bytes from our buffer into a block of `len` bytes.
        let st = unsafe {
            CMBlockBufferReplaceDataBytes(
                self.buf.as_ptr().cast(),
                block.ptr() as CMBlockBufferRef,
                0,
                len,
            )
        };
        if st != 0 {
            return Err(Error::platform(format!("CoreMedia: copy failed ({st})")));
        }
        let timing = CMSampleTimingInfo {
            duration: CMTime::INVALID,
            presentation: CMTime::micros(pts.0),
            decode: CMTime::INVALID,
        };
        let mut sample: CMSampleBufferRef = std::ptr::null_mut();
        // SAFETY: a valid block buffer and format description; one sample of `len` bytes.
        let st = unsafe {
            CMSampleBufferCreateReady(
                std::ptr::null(),
                block.ptr() as CMBlockBufferRef,
                s.format(),
                1,
                1,
                &timing,
                1,
                &len,
                &mut sample,
            )
        };
        if st != 0 || sample.is_null() {
            return Err(Error::platform(format!("CoreMedia: no sample ({st})")));
        }
        let sample = Owned(sample as CFTypeRef);
        let token = self.shared.lock().in_flight.submit();
        let mut info = 0u32;
        // SAFETY: a live session and sample; the callback may run before this returns.
        let st = unsafe {
            VTDecompressionSessionDecodeFrame(
                s.session,
                sample.ptr() as CMSampleBufferRef,
                kVTDecodeFrame_EnableAsynchronousDecompression,
                token as usize as *mut c_void,
                &mut info,
            )
        };
        if st != 0 {
            // Refused outright: undo only if `on_output` did not already run synchronously for
            // this token.
            self.shared.lock().in_flight.cancel(token);
        }
        Ok(st)
    }
}

impl VideoDecoder for VtDecoder {
    fn name(&self) -> String {
        format!(
            "vt.{}",
            if self.family == Family::H264 {
                "h264"
            } else {
                "hevc"
            }
        )
    }

    fn queue(&mut self, data: &[u8], pts: Us, key: bool) -> Result<bool> {
        {
            let q = self.shared.lock();
            if q.errors >= MAX_ERRORS {
                return Err(Error::platform(format!(
                    "VideoToolbox: {} pictures in a row failed ({})",
                    q.errors, self.label
                )));
            }
            if q.ready.len() + self.shown.len() + q.in_flight.total() >= self.max_frames {
                return Ok(false);
            }
        }
        let mut buf = std::mem::take(&mut self.buf);
        let delta_sets = annexb::to_length_prefixed(self.family, data, &mut buf);
        self.buf = buf;
        let is_irap = annexb::length_prefixed_has_irap(self.family, &self.buf);
        let candidate = if let Some(delta) = delta_sets {
            let base = self.pending_params.as_deref().or(self.params.as_deref());
            annexb::merge_param_sets(self.family, base, &delta)
        } else if is_irap {
            self.pending_params.take()
        } else {
            None
        };
        if let Some(merged) = candidate {
            if self.session.is_none() || self.params.as_ref() != Some(&merged) {
                self.apply_params(merged, is_irap)?;
            } else {
                self.pending_params = None;
            }
        }
        if self.buf.is_empty() || self.session.is_none() {
            // Nothing to decode, or nothing to decode it with yet (no parameter sets seen).
            return Ok(true);
        }
        let st = match self.decode(pts)? {
            0 => 0,
            st if st == kVTInvalidSessionErr || st == kVTVideoDecoderMalfunctionErr => {
                // The session died (the Mac slept, or the GPU changed): a new one, once.
                if let Some(p) = self.params.clone() {
                    self.reopen(p)?;
                }
                match self.decode(pts)? {
                    0 => 0,
                    st => {
                        return Err(Error::platform(format!(
                            "VideoToolbox: decode failed ({st})"
                        )))
                    }
                }
            }
            st => {
                self.shared.lock().errors += 1;
                coreplayer_log(&format!("VideoToolbox: picture refused ({st})"));
                st
            }
        };
        if st == 0 {
            self.last_queue = Instant::now();
            if std::mem::take(&mut self.fresh) && key {
                self.lead = Some(pts.0);
            }
        }
        Ok(true)
    }

    fn queue_end(&mut self) -> Result<bool> {
        if let Some(s) = &self.session {
            // SAFETY: a live session.
            unsafe { VTDecompressionSessionFinishDelayedFrames(s.session) };
        }
        self.ended = true;
        Ok(true)
    }

    fn dequeue(&mut self, wait: Duration) -> Result<Option<VideoOut>> {
        let mut q = self.shared.lock();
        let lead = self.lead;
        let can_pop = |q: &Queue, ended: bool, last_queue: Instant| -> bool {
            let Some(front) = q.ready.front() else {
                return false;
            };
            let current_in_flight = q.in_flight.current();
            lead == Some(front.pts)
                || q.ready.len() >= REORDER_DEPTH
                || (ended && current_in_flight == 0)
                || (current_in_flight == 0 && last_queue.elapsed() >= REORDER_IDLE)
        };
        if !can_pop(&q, self.ended, self.last_queue)
            && !(self.ended && q.in_flight.current() == 0)
            && !wait.is_zero()
        {
            q = self
                .shared
                .cv
                .wait_timeout(q, wait)
                .map(|(g, _)| g)
                .unwrap_or_else(|p| p.into_inner().0);
        }
        while can_pop(&q, self.ended, self.last_queue) {
            if let Some(prev) = self.last_emitted_pts {
                if q.ready.front().is_some_and(|p| p.pts < prev) {
                    // Drop open-GOP leading picture whose PTS precedes an already-emitted frame.
                    q.ready.pop_front();
                    continue;
                }
            }
            let front = q.ready.front().expect("checked non-empty");
            let p = front.buffer.ptr() as CVImageBufferRef;
            // SAFETY: a pixel buffer we hold a reference to.
            let size = unsafe {
                (
                    CVPixelBufferGetWidth(p) as u32,
                    CVPixelBufferGetHeight(p) as u32,
                )
            };
            if self.size != Some(size) {
                self.size = Some(size);
                self.max_frames = annexb::frame_cap(size.0, size.1);
                return Ok(Some(VideoOut::Format {
                    width: size.0,
                    height: size.1,
                }));
            }
            let pic = q.ready.pop_front().expect("front was there");
            let pts = Us(pic.pts);
            drop(q);
            self.lead = None;
            self.last_emitted_pts = Some(pic.pts);
            let index = self.shown.put(pic);
            return Ok(Some(VideoOut::Frame { index, pts }));
        }
        if self.ended && q.in_flight.current() == 0 && !self.end_sent {
            self.end_sent = true;
            return Ok(Some(VideoOut::End));
        }
        Ok(None)
    }

    fn release(&mut self, index: usize, at_ns: Option<i64>) -> Result<()> {
        if let (Some(pic), Some(at)) = (self.shown.take(index), at_ns) {
            self.sink
                .frame(pic.buffer.ptr() as *mut c_void, pic.pts, at);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        // Pictures still in flight belong to the old generation and are dropped as they land
        // (`on_output`), so a seek doesn't wait for VideoToolbox to finish decoding them.
        {
            let mut q = self.shared.lock();
            q.in_flight.flush();
            q.ready.clear();
            q.errors = 0;
        }
        self.pending_params = None;
        self.fresh = true;
        self.lead = None;
        self.last_emitted_pts = None;
        self.shown.clear();
        self.ended = false;
        self.end_sent = false;
        self.sink.video_flush();
        Ok(())
    }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        // The session goes first: after it, nothing calls back into `shared`.
        self.session.take();
        self.shown.clear();
        self.sink.video_flush();
    }
}

fn coreplayer_log(line: &str) {
    if std::env::var_os("COREPLAYER_LOG").is_some() {
        eprintln!("coreplayer: {line}");
    }
}
