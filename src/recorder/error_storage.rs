use std::{
    fmt::Debug,
    panic::AssertUnwindSafe,
    sync::{Arc, OnceLock},
};

use parking_lot::Mutex;

use crate::recorder::{
    encoder::{audio::AppendAudioBufferError, video::AppendVideoBufferError},
    stream::StreamStoppedError,
    writer::Unmuxed,
};

struct Callback(Box<dyn FnOnce(Arc<RecordingError>) + Send + 'static>);

#[derive(Debug)]
pub(crate) struct ErrorStorage {
    error: OnceLock<Arc<RecordingError>>,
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

        if self.error.set(error.clone()).is_ok()
            && let Some(callback) = self.callback.lock().take()
        {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| (callback.0)(error)));
        };
    }

    pub(crate) fn get(&self) -> Option<Arc<RecordingError>> {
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

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordingErrorKind {
    UserStopped,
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

            _ => RecordingErrorKind::Internal,
        }
    }
}
