//! The few CoreFoundation, CoreMedia, CoreVideo, VideoToolbox and AudioToolbox calls the
//! binding makes, declared by hand (as `player/android/src/ndk.rs` does for the NDK).

#![allow(
    dead_code,
    non_upper_case_globals,
    non_snake_case,
    clippy::upper_case_acronyms
)]

use std::ffi::c_void;

pub type OSStatus = i32;
pub type CFTypeRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFDataRef = *const c_void;
pub type CFIndex = isize;
pub type CMFormatDescriptionRef = *const c_void;
pub type CMBlockBufferRef = *mut c_void;
pub type CMSampleBufferRef = *mut c_void;
pub type CVImageBufferRef = *mut c_void;
pub type VTDecompressionSessionRef = *mut c_void;
pub type AudioUnit = *mut c_void;
pub type AudioComponent = *mut c_void;

pub const kCFNumberSInt32Type: CFIndex = 3;

#[repr(C)]
pub struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}
#[repr(C)]
pub struct CFDictionaryValueCallBacks {
    _private: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    pub static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    pub static kCFBooleanTrue: CFBooleanRef;
    pub static kCFBooleanFalse: CFBooleanRef;
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: CFIndex,
        key_callbacks: *const CFDictionaryKeyCallBacks,
        value_callbacks: *const CFDictionaryValueCallBacks,
    ) -> CFDictionaryRef;
    pub fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: CFIndex,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    pub fn CFDataCreate(allocator: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
}

/// A CoreFoundation object this code owns one reference to, released on drop.
pub struct Owned(pub CFTypeRef);

// SAFETY: CoreFoundation objects are reference counted with atomic counts; the ones held here
// (dictionaries, numbers, format descriptions, pixel buffers) are immutable once made.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Owned {
    pub fn ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: one reference owned, given back once.
            unsafe { CFRelease(self.0) };
        }
    }
}

/// A CFDictionary of CF keys and values (each retained by the dictionary).
pub fn dict(pairs: &[(CFStringRef, CFTypeRef)]) -> Owned {
    let keys: Vec<*const c_void> = pairs.iter().map(|p| p.0).collect();
    let values: Vec<*const c_void> = pairs.iter().map(|p| p.1).collect();
    // SAFETY: equal-length arrays of valid CF objects, and the CFType callbacks.
    Owned(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            pairs.len() as CFIndex,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    })
}

pub fn number(v: i32) -> Owned {
    // SAFETY: a pointer to one i32, read during the call.
    Owned(unsafe {
        CFNumberCreate(
            std::ptr::null(),
            kCFNumberSInt32Type,
            (&v as *const i32).cast(),
        )
    })
}

pub fn data(bytes: &[u8]) -> Owned {
    // SAFETY: `bytes` is valid for `bytes.len()` bytes; CFDataCreate copies them.
    Owned(unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as CFIndex) })
}

// ---- CoreMedia ----

pub const kCMTimeFlags_Valid: u32 = 1;
pub const kCMBlockBufferAssureMemoryNowFlag: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

impl CMTime {
    pub fn micros(us: i64) -> CMTime {
        CMTime {
            value: us,
            timescale: 1_000_000,
            flags: kCMTimeFlags_Valid,
            epoch: 0,
        }
    }
    pub const INVALID: CMTime = CMTime {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };
    /// In microseconds; None when not a valid time.
    pub fn as_micros(&self) -> Option<i64> {
        if self.flags & kCMTimeFlags_Valid == 0 || self.timescale <= 0 {
            return None;
        }
        Some((self.value as i128 * 1_000_000 / self.timescale as i128) as i64)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CMSampleTimingInfo {
    pub duration: CMTime,
    pub presentation: CMTime,
    pub decode: CMTime,
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    pub static kCMFormatDescriptionExtension_ColorPrimaries: CFStringRef;
    pub static kCMFormatDescriptionExtension_TransferFunction: CFStringRef;
    pub static kCMFormatDescriptionExtension_YCbCrMatrix: CFStringRef;
    pub static kCMFormatDescriptionExtension_FullRangeVideo: CFStringRef;
    pub static kCMFormatDescriptionExtension_MasteringDisplayColorVolume: CFStringRef;
    pub static kCMFormatDescriptionExtension_ContentLightLevelInfo: CFStringRef;
    pub fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_length_size: i32,
        out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    pub fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_length_size: i32,
        extensions: CFDictionaryRef,
        out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    pub fn CMBlockBufferCreateWithMemoryBlock(
        allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    pub fn CMBlockBufferReplaceDataBytes(
        source: *const c_void,
        dest: CMBlockBufferRef,
        offset_into_dest: usize,
        data_length: usize,
    ) -> OSStatus;
    pub fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format: CMFormatDescriptionRef,
        num_samples: isize,
        num_timing_entries: isize,
        timing: *const CMSampleTimingInfo,
        num_size_entries: isize,
        sizes: *const usize,
        out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

// ---- CoreVideo ----

pub const kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: i32 = i32::from_be_bytes(*b"420v");
pub const kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange: i32 = i32::from_be_bytes(*b"x420");

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    pub static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    pub static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    pub static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    pub static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    pub static kCVImageBufferColorPrimaries_SMPTE_C: CFStringRef;
    pub static kCVImageBufferColorPrimaries_P3_D65: CFStringRef;
    pub static kCVImageBufferColorPrimaries_ITU_R_2020: CFStringRef;
    pub static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    pub static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: CFStringRef;
    pub static kCVImageBufferTransferFunction_ITU_R_2100_HLG: CFStringRef;
    pub static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    pub static kCVImageBufferYCbCrMatrix_ITU_R_601_4: CFStringRef;
    pub static kCVImageBufferYCbCrMatrix_ITU_R_2020: CFStringRef;
    pub fn CVPixelBufferGetWidth(pb: CVImageBufferRef) -> usize;
    pub fn CVPixelBufferGetHeight(pb: CVImageBufferRef) -> usize;
}

// ---- VideoToolbox ----

pub const kVTDecodeFrame_EnableAsynchronousDecompression: u32 = 1 << 0;
pub const kVTDecodeFrame_EnableTemporalProcessing: u32 = 1 << 3;
pub const kVTDecodeInfo_FrameDropped: u32 = 1 << 1;
pub const kVTInvalidSessionErr: OSStatus = -12903;
pub const kVTVideoDecoderMalfunctionErr: OSStatus = -12911;

pub type VTDecompressionOutputCallback = extern "C" fn(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image: CVImageBufferRef,
    pts: CMTime,
    duration: CMTime,
);

#[repr(C)]
pub struct VTDecompressionOutputCallbackRecord {
    pub callback: VTDecompressionOutputCallback,
    pub refcon: *mut c_void,
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    pub static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: CFStringRef;
    pub fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        format: CMFormatDescriptionRef,
        decoder_specification: CFDictionaryRef,
        image_buffer_attributes: CFDictionaryRef,
        callback: *const VTDecompressionOutputCallbackRecord,
        out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    pub fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample: CMSampleBufferRef,
        flags: u32,
        frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    pub fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;
    pub fn VTDecompressionSessionFinishDelayedFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;
    pub fn VTDecompressionSessionCanAcceptFormatDescription(
        session: VTDecompressionSessionRef,
        new_format_desc: CMFormatDescriptionRef,
    ) -> u8;
    pub fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

// ---- AudioToolbox (AUHAL, the default output unit) ----

pub const kAudioUnitType_Output: u32 = u32::from_be_bytes(*b"auou");
pub const kAudioUnitSubType_DefaultOutput: u32 = u32::from_be_bytes(*b"def ");
pub const kAudioUnitManufacturer_Apple: u32 = u32::from_be_bytes(*b"appl");
pub const kAudioFormatLinearPCM: u32 = u32::from_be_bytes(*b"lpcm");
pub const kAudioFormatFlagIsSignedInteger: u32 = 1 << 2;
pub const kAudioFormatFlagIsPacked: u32 = 1 << 3;
pub const kAudioUnitProperty_StreamFormat: u32 = 8;
pub const kAudioUnitProperty_AudioChannelLayout: u32 = 19;
pub const kAudioUnitProperty_SetRenderCallback: u32 = 23;
pub const kAudioUnitScope_Input: u32 = 1;
pub const kAudioUnitScope_Output: u32 = 2;
pub const kAudioTimeStampHostTimeValid: u32 = 1 << 1;
pub const kAudioChannelLayoutTag_UseChannelBitmap: u32 = 1 << 16;

#[repr(C)]
pub struct AudioComponentDescription {
    pub component_type: u32,
    pub component_sub_type: u32,
    pub component_manufacturer: u32,
    pub component_flags: u32,
    pub component_flags_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioStreamBasicDescription {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct SMPTETime {
    pub subframes: i16,
    pub subframe_divisor: i16,
    pub counter: u32,
    pub kind: u32,
    pub flags: u32,
    pub hours: i16,
    pub minutes: i16,
    pub seconds: i16,
    pub frames: i16,
}

#[repr(C)]
pub struct AudioTimeStamp {
    pub sample_time: f64,
    pub host_time: u64,
    pub rate_scalar: f64,
    pub word_clock_time: u64,
    pub smpte_time: SMPTETime,
    pub flags: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct AudioBuffer {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct AudioBufferList {
    pub number_buffers: u32,
    pub buffers: [AudioBuffer; 1],
}

#[repr(C)]
pub struct AudioChannelDescription {
    pub label: u32,
    pub flags: u32,
    pub coordinates: [f32; 3],
}

#[repr(C)]
pub struct AudioChannelLayout {
    pub tag: u32,
    pub bitmap: u32,
    pub number_descriptions: u32,
    pub descriptions: [AudioChannelDescription; 1],
}

pub type AURenderCallback = extern "C" fn(
    refcon: *mut c_void,
    flags: *mut u32,
    time: *const AudioTimeStamp,
    bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus;

#[repr(C)]
pub struct AURenderCallbackStruct {
    pub input_proc: AURenderCallback,
    pub input_proc_refcon: *mut c_void,
}

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    pub fn AudioComponentFindNext(
        component: AudioComponent,
        desc: *const AudioComponentDescription,
    ) -> AudioComponent;
    pub fn AudioComponentInstanceNew(component: AudioComponent, out: *mut AudioUnit) -> OSStatus;
    pub fn AudioComponentInstanceDispose(unit: AudioUnit) -> OSStatus;
    pub fn AudioUnitSetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> OSStatus;
    pub fn AudioUnitGetProperty(
        unit: AudioUnit,
        id: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> OSStatus;
    pub fn AudioUnitInitialize(unit: AudioUnit) -> OSStatus;
    pub fn AudioUnitUninitialize(unit: AudioUnit) -> OSStatus;
    pub fn AudioOutputUnitStart(unit: AudioUnit) -> OSStatus;
    pub fn AudioOutputUnitStop(unit: AudioUnit) -> OSStatus;
}

// ---- CoreAudio HAL (default output device latency) ----

pub type AudioObjectID = u32;
pub type AudioDeviceID = AudioObjectID;
pub type AudioStreamID = AudioObjectID;
pub type AudioObjectPropertySelector = u32;
pub type AudioObjectPropertyScope = u32;
pub type AudioObjectPropertyElement = u32;

pub const kAudioObjectSystemObject: AudioObjectID = 1;
pub const kAudioObjectUnknown: AudioObjectID = 0;
pub const kAudioObjectPropertyScopeGlobal: AudioObjectPropertyScope = u32::from_be_bytes(*b"glob");
pub const kAudioObjectPropertyScopeOutput: AudioObjectPropertyScope = u32::from_be_bytes(*b"outp");
pub const kAudioObjectPropertyElementMain: AudioObjectPropertyElement = 0;
pub const kAudioHardwarePropertyDefaultOutputDevice: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"dOut");
pub const kAudioDevicePropertyLatency: AudioObjectPropertySelector = u32::from_be_bytes(*b"ltnc");
pub const kAudioDevicePropertySafetyOffset: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"saft");
pub const kAudioDevicePropertyStreams: AudioObjectPropertySelector = u32::from_be_bytes(*b"stm#");
pub const kAudioDevicePropertyNominalSampleRate: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"nsrt");
pub const kAudioStreamPropertyLatency: AudioObjectPropertySelector = u32::from_be_bytes(*b"ltnc");

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AudioObjectPropertyAddress {
    pub selector: AudioObjectPropertySelector,
    pub scope: AudioObjectPropertyScope,
    pub element: AudioObjectPropertyElement,
}

pub type AudioObjectPropertyListenerProc = extern "C" fn(
    in_object_id: AudioObjectID,
    in_number_addresses: u32,
    in_addresses: *const AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> OSStatus;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    pub fn AudioObjectGetPropertyDataSize(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> OSStatus;
    pub fn AudioObjectGetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;
    pub fn AudioObjectAddPropertyListener(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_listener: AudioObjectPropertyListenerProc,
        in_client_data: *mut c_void,
    ) -> OSStatus;
    pub fn AudioObjectRemovePropertyListener(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_listener: AudioObjectPropertyListenerProc,
        in_client_data: *mut c_void,
    ) -> OSStatus;
}

// ---- the host clock ----

#[repr(C)]
#[derive(Default)]
pub struct MachTimebaseInfo {
    pub numer: u32,
    pub denom: u32,
}

extern "C" {
    pub fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

/// Host time (mach_absolute_time ticks) in nanoseconds: the clock `platform::mono_ns` reads
/// on Apple systems (CLOCK_UPTIME_RAW).
pub fn host_ticks_to_ns(ticks: u64) -> i64 {
    static TB: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    let (n, d) = *TB.get_or_init(|| {
        let mut i = MachTimebaseInfo::default();
        // SAFETY: fills one struct.
        unsafe { mach_timebase_info(&mut i) };
        if i.denom == 0 {
            (1, 1)
        } else {
            (i.numer as u64, i.denom as u64)
        }
    });
    (ticks as u128 * n as u128 / d as u128) as i64
}
