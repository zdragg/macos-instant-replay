//! Pick using Picker, then Stream -> Encoder -> Writer.

mod encoder;
mod offset;
mod picker;
mod stream;
pub(super) mod writer;

use std::{
    ops::Deref,
    sync::{Arc, Mutex},
};

use objc2::rc::Retained;
use objc2_core_foundation::CFRetained;
use objc2_core_media::CMSampleBuffer;
use objc2_screen_capture_kit::SCContentFilter;

use crate::recorder::{encoder::BufferQueue, stream::Stream, writer::RawRecording};

pub fn pick() -> Option<ContentFilter> {
    picker::pick().map(ContentFilter)
}

pub struct ContentFilter(Retained<SCContentFilter>);

impl ContentFilter {
    pub fn start_recording(&self, buffer_duration: f64) -> Recorder {
        Recorder::start(&self.0, buffer_duration)
    }
}

/// A recorder.
///
/// [`Recorder::start()`] starts the recorder and returns a handle. \
/// [`Recorder::get()`] returns an iterator of bytes that can be combined into a HEVC MPEG-4 video.
pub struct Recorder {
    _stream: Stream, // kept alive here
    queue: Arc<Mutex<BufferQueue>>,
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

        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let stream = Stream::start(content_filter, width, height, raw_tx);
        let queue = encoder::spawn(width, height, buffer_duration, raw_rx);

        Self {
            _stream: stream,
            queue,
        }
    }

    /// Returns `None` if nothing has been captured yet
    pub fn get(&self) -> Option<RawRecording> {
        self.queue.lock().unwrap().get()
    }
}

#[derive(Clone, Debug)]
enum SendSampleBuffer {
    Video(CFRetained<CMSampleBuffer>),
    Audio(CFRetained<CMSampleBuffer>),
}

impl Deref for SendSampleBuffer {
    type Target = CMSampleBuffer;
    fn deref(&self) -> &Self::Target {
        match self {
            SendSampleBuffer::Video(buf) => buf,
            SendSampleBuffer::Audio(buf) => buf,
        }
    }
}

// SAFETY: CMSampleBuffer probably wouldn't be modified after the encoding completes
unsafe impl Send for SendSampleBuffer {}
