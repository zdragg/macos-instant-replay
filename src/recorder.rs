//! Pick using Picker, then Stream -> Encoder -> Writer.

mod offset;
mod picker;
mod stream;
mod writer;

use std::{ops::Deref, sync::Arc};

use objc2_core_foundation::CFRetained;
use objc2_core_media::CMSampleBuffer;

use crate::recorder::{stream::Stream, writer::Segments};

/// A recorder.
///
/// [`Recorder::start()`] starts the recorder and returns a handle. \
/// [`Recorder::get()`] returns an iterator of bytes that can be combined into a HEVC MPEG-4 video.
pub struct Recorder {
    _stream: Stream, // kept alive here
    writer_output: Arc<Segments>,
}

impl Recorder {
    /// Start recording. Blocks until the user finishes selection.
    ///
    /// `length_limit` is how long the footage kept in the recorder should be, in seconds.
    ///
    /// Returns `None` if the user cancels the window selection prompt.
    pub fn start(length_limit: usize) -> Option<Self> {
        let content_filter = picker::pick()?;

        let point_pixel_scale = unsafe { content_filter.pointPixelScale() };
        let rect = unsafe { content_filter.contentRect() }.standardize().size;
        // Width and height of the captured video, in pixels
        let (width, height) = (
            (rect.width * f64::from(point_pixel_scale)).round() as usize,
            (rect.height * f64::from(point_pixel_scale)).round() as usize,
        );

        let (buffer_tx, buffer_rx) = std::sync::mpsc::channel();
        let stream = Stream::start(content_filter, width, height, buffer_tx);
        let writer_output = writer::spawn(buffer_rx, width, height, length_limit);

        Some(Self {
            _stream: stream,
            writer_output,
        })
    }

    /// Returns a lazy iterator over fragmented video bytes.
    ///
    /// Blocks until the new segment comes out. The block should
    /// be less than 1 second long.
    ///
    /// Video length should satisfy `length_limit` < video < `length_limit + 1`.
    pub fn get(&self) -> impl Iterator<Item = impl AsRef<[u8]> + Deref<Target = [u8]>> {
        let bytes = self.writer_output.get();
        offset::rebase_timestamps(bytes)
    }
}

enum SendSampleBuffer {
    Video(CFRetained<CMSampleBuffer>),
    Audio(CFRetained<CMSampleBuffer>),
}

impl Deref for SendSampleBuffer {
    type Target = CMSampleBuffer;
    fn deref(&self) -> &Self::Target {
        match self {
            SendSampleBuffer::Audio(buf) => &buf,
            SendSampleBuffer::Video(buf) => &buf,
        }
    }
}

// SAFETY: CMSampleBuffer probably wouldn't be modified after the encoding completes
unsafe impl Send for SendSampleBuffer {}
