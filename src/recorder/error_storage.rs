use std::{
    fmt::Debug,
    panic::AssertUnwindSafe,
    sync::{Arc, OnceLock},
};

use objc2_core_media::CMClock;
use parking_lot::Mutex;

use crate::recorder::{
    encoder::{audio::AppendAudioBufferError, video::AppendVideoBufferError},
    stream::StreamStoppedError,
    writer::Unmuxed,
};

struct Callback(Box<dyn FnOnce(Arc<RecordingError>) + Send + 'static>);

#[derive(Debug)]
pub(crate) struct ErrorStorage {
    // error, error_at (seconds)
    error: OnceLock<(Arc<RecordingError>, f64)>,
    callback: Mutex<Option<Callback>>,
}

impl ErrorStorage {
    pub(crate) fn new(callback: impl FnOnce(Arc<RecordingError>) + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            error: OnceLock::new(),
            callback: Mutex::new(Some(Callback(Box::new(callback)))),
        })
    }

    /// Stores `error`. Calls callback if store success.
    pub(crate) fn set(&self, error: impl Into<InnerRecordingError>) {
        let error = Arc::new(RecordingError(error.into()));

        let now = unsafe { CMClock::host_time_clock().time().seconds() };
        if self.error.set((error.clone(), now)).is_ok()
            && let Some(callback) = self.callback.lock().take()
        {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| (callback.0)(error)));
        };
    }

    pub(crate) fn get(&self) -> Option<(Arc<RecordingError>, f64)> {
        self.error.get().cloned()
    }
}

impl Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<closure>")
    }
}

#[derive(Debug, snafu::Snafu)]
#[snafu(display("failed to get recording"))]
pub struct GetRecordingError {
    recording: Option<Unmuxed>,
    #[snafu(source)]
    reason: Arc<RecordingError>,
}

#[derive(Debug, snafu::Snafu)]
pub struct RecordingError(InnerRecordingError);

#[derive(Debug, snafu::Snafu)]
pub(crate) enum InnerRecordingError {
    #[snafu(transparent)]
    StreamStopped { source: StreamStoppedError },

    #[snafu(context(false), display("failed to append video buffer to encoder"))]
    AppendVideoBuffer { source: AppendVideoBufferError },

    #[snafu(context(false), display("failed to append audio buffer to encoder"))]
    AppendAudioBuffer { source: AppendAudioBufferError },
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RecordingErrorKind {
    UserStopped,
    NoCaptureSource,
    Internal,
}

impl GetRecordingError {
    pub(crate) fn new(recording: Option<Unmuxed>, reason: Arc<RecordingError>) -> Self {
        Self { recording, reason }
    }
    pub fn into_unmuxed(self) -> Option<Unmuxed> {
        self.recording
    }
    pub fn reason(&self) -> &RecordingError {
        &self.reason
    }
}

impl RecordingError {
    pub fn kind(&self) -> RecordingErrorKind {
        match self.0 {
            InnerRecordingError::StreamStopped {
                source: StreamStoppedError::UserStopped { .. },
            } => RecordingErrorKind::UserStopped,

            InnerRecordingError::StreamStopped {
                source: StreamStoppedError::NoCaptureSource { .. },
            } => RecordingErrorKind::NoCaptureSource,

            _ => RecordingErrorKind::Internal,
        }
    }
}
