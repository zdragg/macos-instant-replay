mod common;
mod config;
mod encoder;
mod picker;
mod stream;
mod writer;

use std::sync::{Arc, Mutex, OnceLock};

use objc2::{Message, rc::Retained};
use objc2_foundation::NSError;
use objc2_screen_capture_kit::SCContentFilter;

pub use crate::recorder::config::{Channels, Codec, RecorderConfig, RecorderConfigBuilder};
use crate::recorder::config::{EncoderConfig, StreamConfig};
pub use crate::recorder::writer::RawRecording;
use crate::recorder::{encoder::BufferQueue, stream::Stream};

#[derive(Clone)]
pub struct ContentFilter(Retained<SCContentFilter>);

impl ContentFilter {
    /// use system picker to pick windows
    pub fn pick() -> Option<Self> {
        ensure_supported();
        picker::pick().map(ContentFilter)
    }

    /// create filter from an Apple `SCContentFilter`
    pub fn from(filter: &SCContentFilter) -> Self {
        Self(filter.retain())
    }
}

/// A recorder handle.
pub struct Recorder {
    _stream: Stream, // kept alive here
    queue: Arc<Mutex<BufferQueue>>,
    error: Arc<OnceLock<Retained<NSError>>>,
}

pub struct RecorderError {
    recording: RawRecording,
    reason: Retained<NSError>,
}

impl RecorderError {
    pub fn into_inner(self) -> RawRecording {
        self.recording
    }
    pub fn reason(&self) -> impl std::error::Error {
        &self.reason
    }
}

impl Recorder {
    fn start(stream_config: StreamConfig<'_>, encoder_config: EncoderConfig) -> Self {
        ensure_supported();
        let error = Arc::new(OnceLock::new());
        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let stream = Stream::start(stream_config, raw_tx, error.clone());
        let queue = encoder::spawn(encoder_config, raw_rx);

        Self {
            _stream: stream,
            queue,
            error,
        }
    }

    pub fn get(&self) -> Result<RawRecording, RecorderError> {
        let recording = self.queue.lock().unwrap().get();
        match self.error.get() {
            None => Ok(recording),
            Some(err_reason) => Err(RecorderError {
                recording,
                reason: err_reason.clone(),
            }),
        }
    }
}

/// A function used to check whether the environment is supported.
///
/// The crate makes use of features introduced in macOS version 14.
pub fn is_supported() -> bool {
    objc2::available!(macos = 14.0)
}

#[track_caller]
fn ensure_supported() {
    assert!(
        is_supported(),
        "macos-instant-replay requires macOS 14.0 or later"
    );
}
