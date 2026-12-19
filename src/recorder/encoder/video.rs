use std::{os::raw::c_void, ptr::NonNull, sync::Arc};

use objc2_core_foundation::{CFBoolean, CFNumber, CFRetained};
use objc2_core_media::{CMSampleBuffer, kCMTimeInvalid};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AllowOpenGOP,
    kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, kVTCompressionPropertyKey_RealTime,
};
use parking_lot::Mutex;
use snafu::{OptionExt, ResultExt};

use crate::recorder::{
    AppendBufferSnafu, ErrorStorage,
    config::EncoderConfig,
    encoder::{AppendVideoBufferSnafu, BufferQueue, CheckKeyframeError},
    shared::{SampleBufferKind, StatusError, SyncCMSampleBuffer},
};

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum SpawnVideoEncoderError {
    #[snafu(transparent)]
    Status { source: StatusError },

    #[snafu(display("VTCompressionSession is missing after creation"))]
    CreateVTCompressionSession,
}

pub(crate) struct VideoEncoder {
    session: CFRetained<VTCompressionSession>,
    _output_context_ptr: Arc<VideoOutputContext>, // kept alive to drop later
}

struct VideoOutputContext {
    queue: Arc<Mutex<BufferQueue>>,
    error: Arc<ErrorStorage>,
}

impl VideoEncoder {
    pub(crate) fn new(
        config: EncoderConfig,
        queue: Arc<Mutex<BufferQueue>>,
        error: Arc<ErrorStorage>,
    ) -> Result<Self, SpawnVideoEncoderError> {
        let output_context_ptr = Arc::new(VideoOutputContext { queue, error });

        // Setup compression session
        let mut session_ptr = std::ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                config.width as i32,
                config.height as i32,
                config.codec,
                None,
                None,
                None,
                Some(on_encoded),
                Arc::as_ptr(&output_context_ptr).cast_mut().cast(),
                NonNull::from_mut(&mut session_ptr),
            )
        };
        StatusError::check("VTCompressionSessionCreate", status)?;
        let session = unsafe {
            CFRetained::from_raw(
                NonNull::new(session_ptr).context(CreateVTCompressionSessionSnafu)?,
            )
        };

        let encoder = VideoEncoder {
            session,
            _output_context_ptr: output_context_ptr,
        };

        unsafe {
            // Only allow frames to reference the latest keyframe
            let status = VTSessionSetProperty(
                &encoder.session,
                kVTCompressionPropertyKey_AllowOpenGOP,
                Some(CFBoolean::new(false)),
            );
            StatusError::check("VTSessionSetProperty", status)?;

            // Keep pts and dts in sync
            let status = VTSessionSetProperty(
                &encoder.session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                Some(CFBoolean::new(false)),
            );
            StatusError::check("VTSessionSetProperty", status)?;

            // real time recording + encoding
            let status = VTSessionSetProperty(
                &encoder.session,
                kVTCompressionPropertyKey_RealTime,
                Some(CFBoolean::new(true)),
            );
            StatusError::check("VTSessionSetProperty", status)?;

            // Max time between keyframes, in seconds. Equal to how much longer output
            // might be compared to configured setting.
            let status = VTSessionSetProperty(
                &encoder.session,
                kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                Some(&CFNumber::new_f64(config.max_keyframe_interval)),
            );
            StatusError::check("VTSessionSetProperty", status)?;

            if let Some(avg_bitrate) = config.average_bit_rate {
                let status = VTSessionSetProperty(
                    &encoder.session,
                    kVTCompressionPropertyKey_AverageBitRate,
                    Some(&CFNumber::new_i64(avg_bitrate)),
                );
                StatusError::check("VTSessionSetProperty", status)?;
            }
        }

        Ok(encoder)
    }
}

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum AppendVideoBufferError {
    #[snafu(transparent)]
    Status { source: StatusError },

    #[snafu(display("failed to check whether a buffer was a keyframe"))]
    CheckKeyframe { source: CheckKeyframeError },

    #[snafu(display("failed to get CVImageBuffer from CMSampleBuffer"))]
    GetCVImageBuffer,
}

unsafe extern "C-unwind" fn on_encoded(
    output_context_ptr: *mut c_void,
    _frame_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    buffer_ptr: *mut CMSampleBuffer,
) {
    let VideoOutputContext { queue, error } = unsafe { &*(output_context_ptr.cast()) };
    if let Err(e) = StatusError::check("VTCompressionSessionOutputCallback", status)
        .map_err(AppendVideoBufferError::from)
        .context(AppendVideoBufferSnafu)
        .context(AppendBufferSnafu)
    {
        error.set(e);
        return;
    }

    let buffer = match NonNull::new(buffer_ptr) {
        Some(frame) => unsafe { CFRetained::retain(frame) },
        None => {
            // frame was dropped
            return;
        }
    };

    let result = queue.lock().push(SyncCMSampleBuffer {
        data: buffer,
        kind: SampleBufferKind::Video,
    });
    if let Err(e) = result
        .context(CheckKeyframeSnafu)
        .context(AppendVideoBufferSnafu)
        .context(AppendBufferSnafu)
    {
        error.set(e);
    };
}

impl VideoEncoder {
    pub(crate) fn append(&self, buffer: &CMSampleBuffer) -> Result<(), AppendVideoBufferError> {
        let cv_buffer = unsafe { buffer.image_buffer() }.context(GetCVImageBufferSnafu)?;

        let status = unsafe {
            self.session.encode_frame(
                &cv_buffer,
                buffer.presentation_time_stamp(),
                buffer.duration(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        StatusError::check("VTCompressionSessionEncodeFrame", status)?;

        Ok(())
    }
}

// Runs after `encoder_in` is dropped and the thread finishes.
// Finishes the compression session so it stops using the encoded frame sender,
// then drops the encoded frame sender.
impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // Invalid time will emit all pending frames from the session.
        unsafe { self.session.complete_frames(kCMTimeInvalid) };
        unsafe { self.session.invalidate() };
    }
}
