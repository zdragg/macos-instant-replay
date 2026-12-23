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
    pub use crate::recorder::StartRecorderError;
    pub use crate::recorder::error_storage::{
        GetRecordingError, RecordingError, RecordingErrorKind,
    };
    pub use crate::recorder::picker::{PickContentError, PickContentErrorKind};
    pub use crate::recorder::writer::MuxSampleError;
}

#[doc(hidden)]
pub mod __private {
    pub use crate::recorder::config::nz_duration_impl;
}
