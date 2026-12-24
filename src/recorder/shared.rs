use objc2::rc::Retained;
use objc2_core_foundation::CFRetained;
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::CVPixelBufferGetDataSize;
use objc2_foundation::{NSError, ns_string};
use snafu::OptionExt;

pub(crate) const AUDIO_SAMPLE_RATE: u32 = 48000;

#[derive(Clone, Debug)]
pub(crate) struct SyncCMSampleBuffer {
    pub(crate) buffer: CFRetained<CMSampleBuffer>,
    pub(crate) kind: SampleBufferKind,
}

impl SyncCMSampleBuffer {
    pub(crate) fn new(buffer: CFRetained<CMSampleBuffer>, kind: SampleBufferKind) -> Self {
        Self { buffer, kind }
    }

    pub(crate) fn size(&self) -> usize {
        let block_buffer_size = unsafe { self.as_ref().total_sample_size() };
        let image_buffer_size = match unsafe { self.as_ref().image_buffer() } {
            Some(image_buffer) => CVPixelBufferGetDataSize(&image_buffer),
            None => 0,
        };
        block_buffer_size + image_buffer_size
    }
}

impl AsRef<CMSampleBuffer> for SyncCMSampleBuffer {
    fn as_ref(&self) -> &CMSampleBuffer {
        &self.buffer
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleBufferKind {
    Video,
    Audio,
}

// SAFETY: CMSampleBuffer probably wouldn't be modified after the encoding completes
unsafe impl Send for SyncCMSampleBuffer {}
unsafe impl Sync for SyncCMSampleBuffer {}

#[derive(Debug, snafu::Snafu)]
#[snafu(display("{operation} failed with OSStatus {code}"))]
pub(crate) struct StatusError {
    operation: &'static str,
    code: i32,
}

impl StatusError {
    pub(crate) fn check(operation: &'static str, code: i32) -> Result<(), StatusError> {
        if code == 0 {
            Ok(())
        } else {
            Err(StatusError { operation, code })
        }
    }
}

pub(crate) fn missing_error() -> Retained<NSError> {
    NSError::new(0, ns_string!("__macos-instant-replay.missingError"))
}

#[derive(Debug, snafu::Snafu)]
#[snafu(display("{name} is missing"))]
pub(crate) struct MissingIdentifierError {
    name: &'static str,
}

pub(crate) fn get_identifier_impl<T>(identifier: Option<T>, name: &'static str) -> Result<T, MissingIdentifierError> {
    identifier.context(MissingIdentifierSnafu { name })
}

macro_rules! get_identifier {
    ($name:ident) => {
        $crate::recorder::shared::get_identifier_impl($name, stringify!($name))
    };
}

pub(crate) use get_identifier;
