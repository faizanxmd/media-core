//! The engine's `VideoDecoder` on VideoToolbox.
//!
//! Pictures are decoded asynchronously in display order (temporal processing on), and come
//! back on VideoToolbox's thread into a queue the engine takes them from. Each picture is
//! kept under an index until the engine shows it (`release` with a time: the app gets the
//! CVPixelBuffer and the host time to show it at) or drops it. A flush bumps a generation, so
//! pictures still in flight from before it are thrown away when they arrive.

use super::sys::*;
use crate::annexb::{self, Family};
use crate::sink::Sink;
use crate::slots::Slots;
use coreplayer::codec::DecoderConfig;
use coreplayer::platform::{VideoDecoder, VideoOut};
use coreplayer::{Error, Result, Us};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Decoded pictures (waiting, or held by the engine) before `queue` says "full".
/// Sized well above the reorder window so B-frame pyramids never starve the decoder.
const MAX_DECODED: usize = 20;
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
/// Pictures inside VideoToolbox. Above the deepest reordering HEVC allows (16), so the
/// decoder never waits for input this holds back.
const MAX_IN_FLIGHT: usize = 24;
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
    in_flight: usize,
    total_in_flight: usize,
    delivered: u64,
    gen: usize,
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

/// VideoToolbox's callback: `refcon` is the decoder's `Shared`, `frame_refcon` the
/// generation the picture was queued in.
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
    let mut q = shared.lock();
    q.total_in_flight = q.total_in_flight.saturating_sub(1);
    q.delivered = q.delivered.wrapping_add(1);
    let stale = frame_refcon as usize != q.gen;
    if !stale {
        // Only this generation's pictures count: a flush resets the count without waiting
        // for the old ones, which are dropped here as they land.
        q.in_flight = q.in_flight.saturating_sub(1);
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

/// A VideoToolbox session and the format description it was made for.
struct Session {
    session: VTDecompressionSessionRef,
    _format: Owned,
}

// SAFETY: a VTDecompressionSession may be used from any thread, one call at a time; the
// decoder that owns it is used by one thread at a time.
unsafe impl Send for Session {}

impl Session {
    fn open(
        family: Family,
        params: &[Vec<u8>],
        ten_bit: bool,
        shared: &Arc<Shared>,
    ) -> Result<Session> {
        let ptrs: Vec<*const u8> = params.iter().map(|p| p.as_ptr()).collect();
        let sizes: Vec<usize> = params.iter().map(Vec::len).collect();
        let mut format: CMFormatDescriptionRef = std::ptr::null();
        // SAFETY: arrays of `params.len()` parameter sets, each valid for the call.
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
                    std::ptr::null(),
                    &mut format,
                ),
            }
        };
        if st != 0 || format.is_null() {
            return Err(Error::platform(format!(
                "VideoToolbox: format description failed ({st})"
            )));
        }
        let format = Owned(format);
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
        Ok(Session {
            session,
            _format: format,
        })
    }

    fn format(&self) -> CMFormatDescriptionRef {
        self._format.ptr()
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
    label: String,
    shared: Arc<Shared>,
    session: Option<Session>,
    params: Option<Vec<Vec<u8>>>,
    sink: Arc<Sink>,
    shown: Slots<Picture>,
    size: Option<(u32, u32)>,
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
        // HEVC Main 10, HDR10 and Dolby Vision carry 10-bit pictures.
        let ten_bit = family == Family::Hevc
            && (cfg.mime == "video/dolby-vision" || matches!(cfg.profile, Some(0x02 | 0x1000)));
        let csd: Vec<u8> = cfg.csd.concat();
        let params = annexb::param_sets(family, &csd);
        let shared = Arc::new(Shared {
            q: Mutex::new(Queue::default()),
            cv: Condvar::new(),
        });
        let session = match &params {
            Some(p) => Some(Session::open(family, p, ten_bit, &shared)?),
            // No setup bytes: the session is made from the first picture that carries them.
            None => None,
        };
        Ok(VtDecoder {
            family,
            ten_bit,
            label: cfg.label.clone(),
            shared,
            session,
            params,
            sink,
            shown: Slots::default(),
            size: None,
            ended: false,
            end_sent: false,
            last_queue: Instant::now(),
            buf: Vec::with_capacity(cfg.max_input.min(8 << 20)),
            fresh: true,
            lead: None,
            last_emitted_pts: None,
        })
    }

    /// A new session for new parameter sets (a resolution change, or the first ones).
    fn reopen(&mut self, params: Vec<Vec<u8>>) -> Result<()> {
        if let Some(s) = self.session.take() {
            s.drain();
        }
        self.session = Some(Session::open(
            self.family,
            &params,
            self.ten_bit,
            &self.shared,
        )?);
        self.params = Some(params);
        Ok(())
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
        let (gen, delivered_before) = {
            let mut q = self.shared.lock();
            q.in_flight += 1;
            q.total_in_flight += 1;
            (q.gen, q.delivered)
        };
        let mut info = 0u32;
        // SAFETY: a live session and sample; the callback may run before this returns.
        let st = unsafe {
            VTDecompressionSessionDecodeFrame(
                s.session,
                sample.ptr() as CMSampleBufferRef,
                kVTDecodeFrame_EnableAsynchronousDecompression,
                gen as *mut c_void,
                &mut info,
            )
        };
        if st != 0 {
            // Refused outright: only undo our counts if `on_output` did not already run synchronously.
            let mut q = self.shared.lock();
            if q.delivered == delivered_before {
                q.in_flight = q.in_flight.saturating_sub(1);
                q.total_in_flight = q.total_in_flight.saturating_sub(1);
            }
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
            if q.ready.len() + self.shown.len() >= MAX_DECODED || q.total_in_flight >= MAX_IN_FLIGHT
            {
                return Ok(false);
            }
        }
        let mut buf = std::mem::take(&mut self.buf);
        let delta_sets = annexb::to_length_prefixed(self.family, data, &mut buf);
        self.buf = buf;
        if let Some(delta) = delta_sets {
            if let Some(merged) =
                annexb::merge_param_sets(self.family, self.params.as_deref(), &delta)
            {
                if self.params.as_ref() != Some(&merged) {
                    self.reopen(merged)?;
                }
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
            lead == Some(front.pts)
                || q.ready.len() >= REORDER_DEPTH
                || (ended && q.in_flight == 0)
                || (q.in_flight == 0 && last_queue.elapsed() >= REORDER_IDLE)
        };
        if !can_pop(&q, self.ended, self.last_queue)
            && !(self.ended && q.in_flight == 0)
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
        if self.ended && q.in_flight == 0 && !self.end_sent {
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
            q.gen += 1;
            q.ready.clear();
            q.in_flight = 0;
            q.errors = 0;
        }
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
