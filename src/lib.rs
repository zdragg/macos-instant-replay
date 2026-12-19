#![doc = include_str!("../README.md")]
#![warn(unnameable_types)]

mod recorder;

pub use crate::recorder::Recorder;
pub use crate::recorder::writer::{Muxed, Unmuxed};

pub mod config {
    pub use crate::recorder::config::{Channels, Codec, NonZeroDuration};
    pub use crate::recorder::config::{RecorderConfig, RecorderConfigBuilder};
    pub use crate::recorder::picker::ContentFilter;
}

pub mod error {
    pub use crate::recorder::encoder::audio::AppendAudioBufferError;
    pub use crate::recorder::encoder::video::{AppendVideoBufferError, SpawnVideoEncoderError};
    pub use crate::recorder::encoder::{AppendBufferError, CheckKeyframeError, SpawnEncoderError};
    pub use crate::recorder::picker::PickContentError;
    pub use crate::recorder::shared::{MissingIdentifierError, StatusError};
    pub use crate::recorder::stream::{StartStreamError, StreamStoppedError};
    pub use crate::recorder::version::UnsupportedOSVersionError;
    pub use crate::recorder::writer::MuxSampleError;
    pub use crate::recorder::{GetRecordingError, RecordingError, StartRecorderError};
}

#[doc(hidden)]
pub mod __private {
    pub use crate::recorder::config::nz_duration_impl;
}
