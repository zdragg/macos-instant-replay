pub(crate) mod audio;
pub(crate) mod video;

use std::{
    collections::VecDeque,
    sync::{Arc, mpsc::Receiver},
};

use nunny::NonEmpty;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{CMTime, kCMSampleAttachmentKey_NotSync};
use parking_lot::Mutex;
use snafu::{OptionExt, ResultExt};

use crate::recorder::{
    AppendBufferSnafu, EncoderConfig, ErrorStorage,
    encoder::{
        audio::{AppendAudioBufferError, AudioEncoder},
        video::{AppendVideoBufferError, SpawnVideoEncoderError, VideoEncoder},
    },
    shared::{SampleBufferKind, SyncCMSampleBuffer},
    writer::Unmuxed,
};

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum SpawnEncoderError {
    #[snafu(transparent)]
    Video { source: SpawnVideoEncoderError },
}

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum AppendBufferError {
    #[snafu(display("failed when appending buffer to the video encoder"))]
    AppendVideoBuffer { source: AppendVideoBufferError },

    #[snafu(display("failed when appending buffer to the audio encoder"))]
    AppendAudioBuffer { source: AppendAudioBufferError },
}

pub(crate) fn spawn(
    config: EncoderConfig,
    raw_rx: Receiver<SyncCMSampleBuffer>,
    error: Arc<ErrorStorage>,
) -> Result<Arc<Mutex<BufferQueue>>, SpawnEncoderError> {
    let queue = Arc::new(Mutex::new(BufferQueue::new(config.buffer_duration)));
    let (spawn_error_tx, spawn_error_rx) = std::sync::mpsc::sync_channel(1);

    std::thread::spawn({
        let queue1 = queue.clone();
        let queue2 = queue.clone();
        move || {
            let mut audio_encoder = AudioEncoder::new(queue1);
            let video_encoder = match VideoEncoder::new(config, queue2, error.clone()) {
                Ok(encoder) => {
                    spawn_error_tx.send(Ok(())).unwrap();
                    encoder
                }
                Err(e) => {
                    spawn_error_tx.send(Err(e)).unwrap();
                    return;
                }
            };
            while let Ok(buffer) = raw_rx.recv() {
                if error.get().is_some() {
                    // errored in a callback handler like on_encoded
                    return;
                }
                if let Err(e) = match buffer.kind {
                    SampleBufferKind::Audio => audio_encoder
                        .append(&buffer)
                        .context(AppendAudioBufferSnafu),
                    SampleBufferKind::Video => video_encoder
                        .append(&buffer)
                        .context(AppendVideoBufferSnafu),
                }
                .context(AppendBufferSnafu)
                {
                    error.set(e);
                    return;
                }
            }
            // exit after sender drops
        }
    });
    spawn_error_rx.recv().unwrap()?;

    Ok(queue)
}

pub(crate) struct BufferQueue {
    // how long video should be kept for, in seconds
    duration: f64,
    // (pts, is_keyframe, buffer)
    buffers: VecDeque<(f64, bool, SyncCMSampleBuffer)>,
}

impl BufferQueue {
    fn new(duration: f64) -> Self {
        Self {
            duration,
            buffers: VecDeque::new(),
        }
    }

    fn push(&mut self, buffer: SyncCMSampleBuffer) -> Result<(), CheckKeyframeError> {
        let CMTime {
            value, timescale, ..
        } = unsafe { buffer.presentation_time_stamp() };
        let latest_pts = value as f64 / timescale as f64;
        let is_keyframe = is_keyframe(&buffer)?;

        // drop all before (not including) the frame on this index
        // in other words, pop this many elements from the front
        let mut drop_all_before = 0;
        for (i, (pts, is_keyframe, _)) in self.buffers.iter().enumerate() {
            if !is_keyframe {
                // buffer must begin with a keyframe
                continue;
            }
            if (latest_pts - *pts) > self.duration {
                drop_all_before = i;
            } else {
                break;
            }
        }
        if drop_all_before != 0 {
            self.buffers.drain(..drop_all_before);
        }

        self.buffers.push_back((latest_pts, is_keyframe, buffer));

        Ok(())
    }
    pub(crate) fn get(&self) -> Option<Unmuxed> {
        let buffers: Vec<_> = self
            .buffers
            .iter()
            .map(|(_, _, buf)| buf.to_owned())
            .collect();
        let buffers = NonEmpty::<Vec<_>>::new(buffers).ok()?;
        Some(Unmuxed { buffers })
    }
}

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum CheckKeyframeError {
    #[snafu(display("failed to get sample attachment dictionary from CMSampleBuffer"))]
    GetSampleAttachment,
    #[snafu(display("kCMSampleAttachmentKey_NotSync is not mapped to a CFBoolean"))]
    DowncastNotSync,
}

// <https://developer.apple.com/documentation/coremedia/kcmsampleattachmentkey_notsync>
pub(crate) fn is_keyframe(buffer: &SyncCMSampleBuffer) -> Result<bool, CheckKeyframeError> {
    if buffer.kind != SampleBufferKind::Video {
        return Ok(false);
    }

    let Some(attachments) = (unsafe { buffer.sample_attachments_array(false) }) else {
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
