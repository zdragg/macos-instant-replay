//! Pick using Picker, then Stream -> Encoder -> Writer.

mod encoder_audio;
mod encoder_video;
mod offset;
mod picker;
mod stream;
mod writer;

use std::{
    ops::Deref,
    sync::{Arc, mpsc::Sender},
};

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
    to_encoder: Sender<VideoEncoderCommand>, // Send commands to encoder
}

impl Recorder {
    /// Start recording. Blocks until the user finishes selection. \
    /// Returns None if the user cancels the window selection prompt.
    pub fn start(length_limit: usize) -> Option<Self> {
        let content_filter = picker::pick()?;

        let point_pixel_scale = unsafe { content_filter.pointPixelScale() };
        let rect = unsafe { content_filter.contentRect() }.standardize().size;
        // Width and height of the captured video, in pixels
        let (width, height) = (
            (rect.width * f64::from(point_pixel_scale)).round() as usize,
            (rect.height * f64::from(point_pixel_scale)).round() as usize,
        );

        let (to_video_encoder, from_video_stream) = std::sync::mpsc::channel();
        let (to_audio_encoder, from_audio_stream) = std::sync::mpsc::channel();
        let (to_writer, from_encoder) = std::sync::mpsc::channel();
        let stream = Stream::start(
            content_filter,
            width,
            height,
            to_video_encoder.clone(),
            to_audio_encoder,
        );
        encoder_video::spawn(width, height, from_video_stream, to_writer.clone());
        encoder_audio::spawn(from_audio_stream, to_writer);
        let writer_output = writer::spawn(from_encoder, length_limit);

        Some(Self {
            _stream: stream,
            writer_output,
            to_encoder: to_video_encoder,
        })
    }

    pub fn get(&self) -> impl Iterator<Item = impl AsRef<[u8]>> {
        // Force a keyframe ASAP, then a new segment will form
        self.to_encoder
            .send(VideoEncoderCommand::ForceKeyframe)
            .unwrap();
        // Blocks until a new segment comes out
        let bytes = self.writer_output.get();
        offset::rebase_timestamps(bytes)
    }
}

enum VideoEncoderCommand {
    Encode(CFRetained<CMSampleBuffer>),
    ForceKeyframe,
}

enum AudioEncoderCommand {
    Encode(CFRetained<CMSampleBuffer>),
}

// SAFETY: The stream probably wouldn't modify the buffer after outputting it
unsafe impl Send for VideoEncoderCommand {}
unsafe impl Send for AudioEncoderCommand {}

pub(super) struct EncodedCMSampleBuffer(CFRetained<CMSampleBuffer>);

impl Deref for EncodedCMSampleBuffer {
    type Target = CMSampleBuffer;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// SAFETY: CMSampleBuffer probably wouldn't be modified after the encoding completes
unsafe impl Send for EncodedCMSampleBuffer {}
