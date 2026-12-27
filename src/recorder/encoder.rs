pub(crate) mod audio;
pub(crate) mod video;

use std::{
    collections::VecDeque,
    fmt::Debug,
    sync::{Arc, mpsc::Receiver},
};

use nunny::NonEmpty;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::kCMSampleAttachmentKey_NotSync;
use parking_lot::Mutex;
use snafu::OptionExt;

use crate::recorder::{
    EncoderConfig, ErrorStorage,
    encoder::{
        audio::AudioEncoder,
        video::{SpawnVideoEncoderError, VideoEncoder},
    },
    shared::{SampleBufferKind, SyncCMSampleBuffer},
    writer::Unmuxed,
};

#[derive(Debug, snafu::Snafu)]
pub(crate) enum SpawnEncoderError {
    #[snafu(context(false), display("failed to spawn video encoder"))]
    SpawnVideo { source: SpawnVideoEncoderError },

    #[snafu(display("tried to spawn video encoder but the handler was dropped"))]
    SpawnVideoHandlerDropped,

    #[snafu(context(false), display("failed to spawn thread for the encoder"))]
    SpawnThread { source: std::io::Error },
}

pub(crate) fn spawn(
    config: EncoderConfig,
    raw_rx: Receiver<(SyncCMSampleBuffer, SampleBufferKind)>,
    error: Arc<ErrorStorage>,
) -> Result<Arc<Mutex<BufferQueue>>, SpawnEncoderError> {
    let queue = Arc::new(Mutex::new(BufferQueue::new(config.buffer_duration)));
    let (video_init_tx, video_init_rx) = std::sync::mpsc::channel();

    std::thread::Builder::new()
        .name("macos-instant-replay encoder".into())
        .spawn({
            let queue1 = queue.clone();
            let queue2 = queue.clone();
            move || {
                let mut audio_encoder = AudioEncoder::new(queue1);
                let video_encoder = match VideoEncoder::new(config, queue2, error.clone()) {
                    Ok(encoder) => {
                        let _ = video_init_tx.send(Ok(()));
                        encoder
                    }
                    Err(e) => {
                        let _ = video_init_tx.send(Err(e));
                        return;
                    }
                };
                while let Ok((buffer, kind)) = raw_rx.recv() {
                    if error.get().is_some() {
                        // errored in a callback handler like on_encoded
                        return;
                    }
                    match kind {
                        SampleBufferKind::Audio => {
                            if let Err(e) = audio_encoder.append(buffer) {
                                error.set(e);
                                return;
                            }
                        }
                        SampleBufferKind::Video => {
                            if let Err(e) = video_encoder.append(buffer) {
                                error.set(e);
                                return;
                            }
                        }
                    };
                }
                // exit after sender drops
            }
        })?;

    video_init_rx
        .recv()
        .map_err(|_| SpawnVideoHandlerDroppedSnafu.build())??;

    Ok(queue)
}

pub(crate) struct BufferQueue {
    // how long video should be kept for, in seconds
    max_duration: f64,
    // (pts, is_keyframe, buffer)
    video_buffers: VecDeque<(f64, bool, SyncCMSampleBuffer)>,
    // (pts, buffer)
    audio_buffers: VecDeque<(f64, SyncCMSampleBuffer)>,
}

impl BufferQueue {
    fn new(max_duration: f64) -> Self {
        Self {
            max_duration,
            video_buffers: VecDeque::new(),
            audio_buffers: VecDeque::new(),
        }
    }

    // pop everything before threshold
    fn pop_outdated(&mut self, threshold: f64) {
        let mut drop_before = 0;
        // Since drop_before is set to a keyframe's index, drain(..drop_before) will
        // drain everything before the keyframe and places it at the 0th index. This
        // also guarantees that the queue is never completely drained, leaving at
        // least one buffer (assuming it began with one buffer).
        for (i, (pts, is_keyframe, _)) in self.video_buffers.iter().enumerate() {
            if !is_keyframe {
                continue;
            }
            if *pts < threshold {
                drop_before = i;
            } else {
                break;
            }
        }
        self.video_buffers.drain(..drop_before);

        let threshold = match self.video_buffers.back() {
            // long idle mode, drop based on real time
            Some((pts, _, _)) if *pts < threshold => threshold,
            // not long idle mode, keep as much as the video buffer does
            _ => self.video_buffers.get(0).map(|(pts, _, _)| *pts).unwrap_or(0.),
        };

        drop_before = 0;
        // The audio queue is similarly drained and leaves at least one buffer.
        // No keyframes for the audio queue.
        for (i, (pts, _)) in self.audio_buffers.iter().enumerate() {
            if *pts < threshold {
                drop_before = i;
            } else {
                break;
            }
        }
        self.audio_buffers.drain(..drop_before);
    }

    fn push_video(&mut self, buffer: SyncCMSampleBuffer) -> Result<(), CheckKeyframeError> {
        let latest_pts = unsafe { buffer.pts().seconds() };
        let threshold = latest_pts - self.max_duration;
        self.pop_outdated(threshold);

        self.video_buffers
            .push_back((latest_pts, is_keyframe(&buffer)?, buffer));

        Ok(())
    }

    fn push_audio(&mut self, buffer: SyncCMSampleBuffer) {
        let latest_pts = unsafe { buffer.pts().seconds() };
        let threshold = latest_pts - self.max_duration;
        self.pop_outdated(threshold);

        self.audio_buffers.push_back((latest_pts, buffer));
    }

    pub(crate) fn get(&mut self, end_time: f64) -> Option<Unmuxed> {
        let threshold = end_time - self.max_duration;
        self.pop_outdated(threshold);

        let audio_buffers: Vec<_> = self.audio_buffers.iter().map(|(_, buf)| buf.to_owned()).collect();
        let video_buffers: Vec<_> = self.video_buffers.iter().map(|(_, _, buf)| buf.to_owned()).collect();
        let video_buffers = NonEmpty::<Vec<_>>::new(video_buffers).ok()?;

        Some(Unmuxed {
            max_duration: self.max_duration,
            end_time,
            audio_buffers,
            video_buffers,
        })
    }
}

#[derive(Debug, snafu::Snafu)]
pub(crate) enum CheckKeyframeError {
    #[snafu(display("failed to get sample attachment dictionary from CMSampleBuffer"))]
    GetSampleAttachment,
    #[snafu(display("kCMSampleAttachmentKey_NotSync is not mapped to a CFBoolean"))]
    DowncastNotSync,
}

// <https://developer.apple.com/documentation/coremedia/kcmsampleattachmentkey_notsync>
pub(crate) fn is_keyframe(buffer: &SyncCMSampleBuffer) -> Result<bool, CheckKeyframeError> {
    let Some(attachments) = (unsafe { buffer.0.sample_attachments_array(false) }) else {
        // no attachments -> no NotSync -> Sync -> is keyframe
        return Ok(true);
    };
    // SAFETY: All sample keys are CFStrings. <https://developer.apple.com/documentation/coremedia/sample-attachment-keys>
    let attachments = unsafe { attachments.cast_unchecked::<CFDictionary<CFString, CFType>>() };

    // The buffer should only have one sample
    // which means that there should only be one attachment.
    let dict = attachments.get(0).context(GetSampleAttachmentSnafu)?;
    match dict.get(unsafe { kCMSampleAttachmentKey_NotSync }) {
        Some(not_keyframe) => {
            let not_keyframe = CFRetained::downcast::<CFBoolean>(not_keyframe)
                .ok()
                .context(DowncastNotSyncSnafu)?
                .value();
            Ok(!not_keyframe)
        }
        // No NotSync -> Sync -> is keyframe
        None => Ok(true),
    }
}

impl Debug for BufferQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let video_size: usize = self.video_buffers.iter().map(|(_, _, buf)| buf.size()).sum();
        let first_video_pts = self.video_buffers.front().map(|(pts, _, _)| *pts);
        let last_video_pts = self.video_buffers.back().map(|(pts, _, _)| *pts);

        let audio_size: usize = self.audio_buffers.iter().map(|(_, buf)| buf.size()).sum();
        let first_audio_pts = self.audio_buffers.front().map(|(pts, _)| *pts);
        let last_audio_pts = self.audio_buffers.back().map(|(pts, _)| *pts);

        f.debug_struct("BufferQueue")
            .field("max_duration", &self.max_duration)
            // video
            .field("video_buffers", &self.video_buffers.len())
            .field("video_size", &video_size)
            .field("first_video_pts", &first_video_pts)
            .field("last_pts_secs", &last_video_pts)
            // audio
            .field("audio_buffers", &self.audio_buffers.len())
            .field("audio_size", &audio_size)
            .field("first_audio_pts", &first_audio_pts)
            .field("last_audio_pts", &last_audio_pts)
            .finish()
    }
}
