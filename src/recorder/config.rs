use std::{num::NonZeroU16, sync::Arc, time::Duration};

use bon::Builder;
use objc2_core_media::{
    CMTime, CMTimeFlags, CMVideoCodecType, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};

use crate::{
    Recorder,
    error::RecordingError,
    recorder::{StartRecorderError, picker::ContentFilter},
};

#[derive(Builder, Debug, Clone)]
pub struct RecorderConfig {
    // stream settings
    //
    /// Filter for what windows / displays to capture.
    pub filter: ContentFilter,
    /// If unset, uses original width of selected content.
    pub width: Option<usize>,
    /// If unset, ses original length of selected content.
    pub height: Option<usize>,
    /// If unset, uses the display's native refresh rate.
    pub maximum_frame_rate: Option<NonZeroU16>,
    /// Whether the cursor is visible.
    #[builder(default = true)]
    pub shows_cursor: bool,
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
    pub buffer_duration: NonZeroDuration,
    /// The video codec to use.
    #[builder(default = Codec::Hevc)]
    pub codec: Codec,
    /// The maximum interval between video keyframes.
    ///
    /// In my testing, the keyframe interval often is approximately equal to this value itself.
    /// See the documentation for the `buffer_duration` field to see how this value can affect
    /// the actual buffer duration.
    #[builder(default = crate::nz_duration!(Duration::from_secs(1)))]
    pub max_keyframe_interval: NonZeroDuration,
    /// The target "desired" bit rate setting for the encoder, aimed to be achieved at long term.
    pub average_bit_rate: Option<u32>,
}

/// Duration, but never zero.
///
/// # Examples
///
/// This will compile:
///
/// ```
/// # use core::time::Duration;
/// # use macos_instant_replay::nz_duration;
/// let nonzero_duration = nz_duration!(Duration::from_secs(123));
/// ```
///
/// This will fail to compile:
///
/// ```compile_fail
/// # use core::time::Duration;
/// # use macos_instant_replay::nz_duration;
/// let zero_duration = nz_duration!(Duration::ZERO); // [E0080]
/// ```
#[derive(Debug, Clone)]
pub struct NonZeroDuration(pub(crate) Duration);

pub const fn nz_duration_impl(duration: Duration) -> NonZeroDuration {
    if duration.is_zero() {
        panic!("duration must not be zero")
    } else {
        NonZeroDuration(duration)
    }
}

#[macro_export]
macro_rules! nz_duration {
    ($duration:expr) => {{
        const __DURATION: ::core::time::Duration = $duration;
        {
            const NZ_DURATION: $crate::config::NonZeroDuration =
                $crate::__private::nz_duration_impl(__DURATION);
            NZ_DURATION
        }
    }};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Channels {
    Mono,
    #[default]
    Stereo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Codec {
    #[default]
    Hevc,
    H264,
}

pub(crate) struct StreamConfig {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) filter: ContentFilter,
    pub(crate) minimum_frame_interval: CMTime,
    pub(crate) shows_cursor: bool,
    pub(crate) excludes_current_process_audio: bool,
    pub(crate) channel_count: isize,
    pub(crate) captures_audio: bool,
}

pub(crate) struct EncoderConfig {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) buffer_duration: f64,
    pub(crate) codec: CMVideoCodecType,
    pub(crate) max_keyframe_interval: f64,
    pub(crate) average_bit_rate: Option<i64>,
}

impl RecorderConfig {
    fn stream(&self, width: usize, height: usize) -> StreamConfig {
        let minimum_frame_interval = {
            let (value, timescale) = match self.maximum_frame_rate {
                // use display's native refresh rate
                None => (0, 1),
                // 1/fps = seconds between frames
                Some(fps) => (1, i32::from(fps.get())),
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
            filter: self.filter.clone(),
            minimum_frame_interval,
            shows_cursor: self.shows_cursor,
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
            buffer_duration: self.buffer_duration.0.as_secs_f64(),
            codec,
            max_keyframe_interval: self.max_keyframe_interval.0.as_secs_f64(),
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
                    #[allow(clippy::cast_possible_truncation)]
                    None => (rect.width * f64::from(point_pixel_scale)).round() as usize,
                };
                let height = match height {
                    Some(height) => height,
                    #[allow(clippy::cast_possible_truncation)]
                    None => (rect.height * f64::from(point_pixel_scale)).round() as usize,
                };
                (width, height)
            }
        }
    }

    /// Starts a recording with this config.
    /// Returns a handle to manage the recording.
    pub fn start_recording(&self) -> Result<Recorder, StartRecorderError> {
        let (width, height) = self.resolution();
        Recorder::start(
            self.stream(width, height),
            self.encoder(width, height),
            |_| {},
        )
    }

    /// Starts a recording with this config and an error handler.
    /// Returns a handle to manage the recording.
    ///
    /// The error handler is called whenever the recording encounters an error
    /// that causes the recording to stop.
    pub fn start_recording_with(
        &self,
        error_callback: impl Fn(Arc<RecordingError>) + Send + Sync + 'static,
    ) -> Result<Recorder, StartRecorderError> {
        let (width, height) = self.resolution();
        Recorder::start(
            self.stream(width, height),
            self.encoder(width, height),
            error_callback,
        )
    }
}
