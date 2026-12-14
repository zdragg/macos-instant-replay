use std::num::NonZeroU16;

use bon::Builder;
use objc2_core_media::{
    CMTime, CMTimeFlags, CMVideoCodecType, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_screen_capture_kit::SCContentFilter;

use crate::{ContentFilter, Recorder};

#[derive(Builder)]
pub struct RecorderConfig {
    // stream settings
    //
    /// Filter for what windows / displays to capture.
    pub filter: ContentFilter,
    /// If unset, uses original width of selected content.
    pub width: Option<usize>,
    /// If unset, ses original length of selected content.
    pub height: Option<usize>,
    /// When set to 0, captures at display's native refresh rate. If unset, uses 60fps.
    #[builder(default = 60)]
    pub maximum_frame_rate: u16,
    /// Whether the cursor is visible.
    #[builder(default = true)]
    pub shows_cursor: bool,
    /// Whether a circle is drawn around the cursor click.
    #[builder(default = false)]
    pub show_mouse_clicks: bool,
    /// Whether audio from this current process is excluded.
    #[builder(default = false)]
    pub excludes_current_process_audio: bool,
    /// Whether to capture stereo or mono audio.
    #[builder(default = Channels::Stereo)]
    pub audio_channels: Channels,
    /// Whether to capture audio.
    #[builder(default = true)]
    pub captures_audio: bool,

    // encoder settings
    //
    /// How long the video kept in memory should be.
    ///
    /// The app is allowed to keep a keyframe interval's worth of extra video in memory.
    /// In other words, the actual outputted video duration would be anywhere from
    /// `buffer_duration` to `buffer_duration + max_keyframe_interval`.
    pub buffer_duration: f64,
    /// The video codec to use.
    #[builder(default = Codec::Hevc)]
    pub codec: Codec,
    /// The maximum interval between video keyframes.
    ///
    /// In my testing, the keyframe interval often is approximately equal to this value itself.
    /// See the documentation for the `buffer_duration` field to see how this value can affect
    /// the actual buffer duration.
    #[builder(default = NonZeroU16::MIN)]
    pub max_keyframe_interval: NonZeroU16,
    /// The target "desired" bit rate setting for the encoder, aimed to be achieved at long term.
    pub average_bit_rate: Option<u32>,
}

pub enum Channels {
    Mono,
    Stereo,
}

pub enum Codec {
    Hevc,
    H264,
}

pub(super) struct StreamConfig<'a> {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) filter: &'a SCContentFilter,
    pub(super) minimum_frame_interval: CMTime,
    pub(super) shows_cursor: bool,
    pub(super) show_mouse_clicks: bool,
    pub(super) excludes_current_process_audio: bool,
    pub(super) channel_count: isize,
    pub(super) captures_audio: bool,
}

pub(super) struct EncoderConfig {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) buffer_duration: f64,
    pub(super) codec: CMVideoCodecType,
    pub(super) max_keyframe_interval: i32,
    pub(super) average_bit_rate: Option<i64>,
}

impl RecorderConfig {
    fn stream(&self, width: usize, height: usize) -> StreamConfig<'_> {
        let minimum_frame_interval = {
            let (value, timescale) = if self.maximum_frame_rate == 0 {
                // Zero, which indicates that the system uses the maximum supported frame rate.
                (0, 1)
            } else {
                (1, i32::from(self.maximum_frame_rate))
            };
            CMTime {
                value,
                timescale,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            }
        };
        let channel_count = match self.audio_channels {
            Channels::Mono => 1,
            Channels::Stereo => 2,
        };

        StreamConfig {
            width,
            height,
            filter: &self.filter.0,
            minimum_frame_interval,
            shows_cursor: self.shows_cursor,
            show_mouse_clicks: self.show_mouse_clicks,
            excludes_current_process_audio: self.excludes_current_process_audio,
            channel_count,
            captures_audio: self.captures_audio,
        }
    }

    fn encoder(&self, width: usize, height: usize) -> EncoderConfig {
        let codec = match self.codec {
            Codec::Hevc => kCMVideoCodecType_HEVC,
            Codec::H264 => kCMVideoCodecType_H264,
        };
        let average_bit_rate = self.average_bit_rate.map(i64::from);
        EncoderConfig {
            width,
            height,
            buffer_duration: self.buffer_duration,
            codec,
            max_keyframe_interval: i32::from(self.max_keyframe_interval.get()),
            average_bit_rate,
        }
    }

    fn resolution(&self) -> (usize, usize) {
        // Width and height of the captured video, in pixels
        match (self.width, self.height) {
            (Some(width), Some(height)) => (width, height),
            (width, height) => {
                let point_pixel_scale = unsafe { self.filter.0.pointPixelScale() };
                let rect = unsafe { self.filter.0.contentRect() }.standardize().size;
                let width = match width {
                    Some(width) => width,
                    None => (rect.width * f64::from(point_pixel_scale)).round() as usize,
                };
                let height = match height {
                    Some(height) => height,
                    None => (rect.height * f64::from(point_pixel_scale)).round() as usize,
                };
                (width, height)
            }
        }
    }

    pub fn start_recording(&self) -> Recorder {
        let (width, height) = self.resolution();
        Recorder::start(self.stream(width, height), self.encoder(width, height))
    }
}
