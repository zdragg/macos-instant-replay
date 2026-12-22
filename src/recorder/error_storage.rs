use std::{
    panic::AssertUnwindSafe,
    sync::{Arc, OnceLock},
};

use parking_lot::Mutex;

use crate::recorder::writer::Unmuxed;

type Callback = Box<dyn FnOnce(Arc<RecordingError>) + Send + 'static>;

pub(crate) struct ErrorStorage {
    error: OnceLock<Arc<RecordingError>>,
    callback: Mutex<Option<Callback>>,
}

impl ErrorStorage {
    pub(crate) fn new(callback: impl FnOnce(Arc<RecordingError>) + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            error: OnceLock::new(),
            callback: Mutex::new(Some(Box::new(callback))),
        })
    }

    /// Stores `error`. Calls callback if store success.
    pub(crate) fn set(&self, error: impl Into<InnerRecordingError>) {
        let error = Arc::new(RecordingError(error.into()));

        if self.error.set(error.clone()).is_ok()
            && let Some(callback) = self.callback.lock().take()
        {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| callback(error)));
        };
    }

    pub(crate) fn get(&self) -> Option<Arc<RecordingError>> {
        self.error.get().cloned()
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
    StreamStopped {
        source: crate::recorder::stream::StreamStoppedError,
    },

    #[snafu(context(false), display("failed to append video buffer to encoder"))]
    AppendVideoBuffer {
        source: crate::recorder::encoder::video::AppendVideoBufferError,
    },

    #[snafu(context(false), display("failed to append audio buffer to encoder"))]
    AppendAudioBuffer {
        source: crate::recorder::encoder::audio::AppendAudioBufferError,
    },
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
    pub fn is_user_stopped(&self) -> bool {
        self.0.is_user_stopped()
    }
}

impl InnerRecordingError {
    pub(crate) fn is_user_stopped(&self) -> bool {
        matches!(self, InnerRecordingError::StreamStopped { source } if source.is_user_stopped())
    }
}
