//! Live H.264 from the Mac's hardware encoder (VideoToolbox), for a pane's mirror: set for low lag
//! (no reordering, no frames held), a key frame only when asked. `mp4` is the recordings'.

use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::time::Instant;

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMTimeInvalid};
use objc2_core_video::*;
use objc2_video_toolbox::*;

const H264: u32 = u32::from_be_bytes(*b"avc1");

/// An encoded frame (Annex B, its parameter sets before a key frame), and when it was handed over.
pub struct Coded {
    pub data: Vec<u8>,
    pub begun: Instant,
}

/// Each frame as it comes out, or why the encoder failed (a status of VideoToolbox's).
type Sink = Box<dyn Fn(Result<Coded, i32>) + Send + Sync>;

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    _sink: Box<Sink>,
}
// SAFETY: VideoToolbox sessions may be used from any thread, one at a time.
unsafe impl Send for Encoder {}

unsafe extern "C-unwind" fn coded(
    sink: *mut c_void,
    begun: *mut c_void,
    status: i32,
    _: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: `begun` is the box `encode` leaked for this frame; `sink` outlives the session.
    let (begun, sink) = unsafe { (*Box::from_raw(begun as *mut Instant), &*(sink as *const Sink)) };
    if status != 0 {
        return sink(Err(status));
    }
    // None: a frame it chose to skip.
    let Some(sample) = (unsafe { sample.as_ref() }) else { return };
    if let Some(data) = unsafe { annex_b(sample) } {
        sink(Ok(Coded { data, begun }));
    }
}

/// The sample's units, each length swapped for a start code.
unsafe fn annex_b(sample: &CMSampleBuffer) -> Option<Vec<u8>> {
    const START: [u8; 4] = [0, 0, 0, 1];
    let block = unsafe { sample.data_buffer() }?;
    let mut avcc = vec![0u8; unsafe { block.data_length() }];
    if unsafe { block.copy_data_bytes(0, avcc.len(), NonNull::new(avcc.as_mut_ptr() as *mut c_void)?) } != 0 {
        return None;
    }
    let mut units = Vec::new();
    let mut rest = &avcc[..];
    while rest.len() > 4 {
        let n = u32::from_be_bytes(rest[..4].try_into().ok()?) as usize;
        units.push(rest.get(4..4 + n)?);
        rest = &rest[4 + n..];
    }
    let mut out = Vec::with_capacity(avcc.len() + 128);
    if units.iter().any(|u| u.first().is_some_and(|b| b & 31 == 5)) {
        let format = unsafe { sample.format_description() }?;
        for n in 0..2 {
            let (mut at, mut size) = (std::ptr::null(), 0);
            if unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &format,
                    n,
                    &mut at,
                    &mut size,
                    null_mut(),
                    null_mut(),
                )
            } != 0
            {
                return None;
            }
            out.extend(START);
            out.extend(unsafe { std::slice::from_raw_parts(at, size) });
        }
    }
    for unit in units {
        out.extend(START);
        out.extend(unit);
    }
    Some(out)
}

fn dict(key: &CFString, value: &CFType) -> CFRetained<CFDictionary<CFString, CFType>> {
    CFDictionary::from_slices(&[key], &[value])
}

impl Encoder {
    /// `high`: the High profile, sharper for its bits, for a device that takes it; else Baseline.
    pub fn new(
        width: i32,
        height: i32,
        fps: i32,
        bps: i32,
        high: bool,
        sink: impl Fn(Result<Coded, i32>) + Send + Sync + 'static,
    ) -> Result<Self, i32> {
        let sink: Box<Sink> = Box::new(Box::new(sink));
        let profile = match high {
            true => unsafe { kVTProfileLevel_H264_ConstrainedHigh_AutoLevel },
            false => unsafe { kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel },
        };
        let mut session = null_mut();
        // SAFETY: the callback matches, and `sink` is kept beside the session.
        let status = unsafe {
            let spec = dict(kVTVideoEncoderSpecification_EnableLowLatencyRateControl, CFBoolean::new(true));
            VTCompressionSession::create(
                None,
                width,
                height,
                H264,
                Some(spec.as_opaque()),
                None,
                None,
                Some(coded),
                &*sink as *const Sink as *mut c_void,
                NonNull::from(&mut session),
            )
        };
        let session = NonNull::new(session).filter(|_| status == 0).ok_or(status)?;
        let new = Self { session: unsafe { CFRetained::from_raw(session) }, _sink: sink };
        unsafe {
            new.set(kVTCompressionPropertyKey_RealTime, CFBoolean::new(true));
            new.set(kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false));
            new.set(kVTCompressionPropertyKey_ProfileLevel, profile);
            new.set(kVTCompressionPropertyKey_ExpectedFrameRate, &CFNumber::new_i32(fps));
            new.set(kVTCompressionPropertyKey_AverageBitRate, &CFNumber::new_i32(bps));
            // A key frame only when asked.
            new.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &CFNumber::new_i32(1 << 20));
            new.set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
            new.set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
            new.set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);
        }
        Ok(new)
    }

    fn set(&self, key: &CFString, value: &CFType) {
        let status = unsafe { VTSessionSetProperty(&self.session, key, Some(value)) };
        if status != 0 {
            eprintln!("encoder: {key} not set ({status})");
        }
    }

    /// `at_us` is later than the frame before's. `source`, a `CVPixelBufferRef`, scaled to the session's size if it is another. False: refused.
    ///
    /// # Safety
    /// `source` is a live `CVPixelBufferRef` nothing writes any more; it is retained while it is read.
    pub unsafe fn encode(&self, source: *mut c_void, at_us: i64, key: bool) -> bool {
        let Some(buffer) = (unsafe { (source as *const CVPixelBuffer).as_ref() }) else { return false };
        let begun = Box::into_raw(Box::new(Instant::now())) as *mut c_void;
        let options = key.then(|| dict(unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }, CFBoolean::new(true)));
        let status = unsafe {
            self.session.encode_frame(
                buffer,
                CMTime::new(at_us, 1_000_000),
                kCMTimeInvalid,
                options.as_ref().map(|o| o.as_opaque()),
                begun,
                null_mut(),
            )
        };
        if status != 0 {
            // Refused: no callback takes it.
            drop(unsafe { Box::from_raw(begun as *mut Instant) });
        }
        status == 0
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Each frame still in it comes out first: no callback after this, so `_sink` may go.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
        }
    }
}
