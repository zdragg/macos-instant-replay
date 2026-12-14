mod common;
mod encoder;
mod picker;
mod stream;
pub(super) mod writer;

use std::sync::{Arc, Mutex, OnceLock};

use objc2::{Message, rc::Retained};
use objc2_foundation::NSError;
use objc2_screen_capture_kit::SCContentFilter;

use crate::recorder::{encoder::BufferQueue, stream::Stream, writer::RawRecording};

pub struct ContentFilter(Retained<SCContentFilter>);

impl ContentFilter {
    /// use system picker to pick windows
    pub fn pick() -> Option<Self> {
        picker::pick().map(ContentFilter)
    }

    /// create filter from an Apple `SCContentFilter`
    pub fn from(filter: &SCContentFilter) -> Self {
        Self(filter.retain())
    }

    /// begin the recording process
    pub fn start_recording(&self, buffer_duration: f64) -> Recorder {
        Recorder::start(&self.0, buffer_duration)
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
    /// Start recording. Blocks until the user finishes selection.
    ///
    /// `buffer_duration` is how long the footage kept in the recorder should be, in seconds.
    ///
    /// Returns `None` if the user cancels the window selection prompt.
    fn start(content_filter: &SCContentFilter, buffer_duration: f64) -> Self {
        let point_pixel_scale = unsafe { content_filter.pointPixelScale() };
        let rect = unsafe { content_filter.contentRect() }.standardize().size;
        // Width and height of the captured video, in pixels
        let (width, height) = (
            (rect.width * f64::from(point_pixel_scale)).round() as usize,
            (rect.height * f64::from(point_pixel_scale)).round() as usize,
        );

        let error = Arc::new(OnceLock::new());
        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let stream = Stream::start(content_filter, width, height, raw_tx, error.clone());
        let queue = encoder::spawn(width, height, buffer_duration, raw_rx);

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
