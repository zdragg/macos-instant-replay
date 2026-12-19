pub(crate) mod config;
pub(crate) mod encoder;
pub(crate) mod picker;
pub(crate) mod shared;
pub(crate) mod stream;
pub(crate) mod writer;

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

use crate::recorder::config::{EncoderConfig, StreamConfig};
use crate::recorder::writer::Unmuxed;
use crate::recorder::{encoder::BufferQueue, stream::Stream};

type Callback = Box<dyn FnOnce(Arc<RecordingError>) + Send + 'static>;

pub(crate) struct ErrorStorage {
    error: OnceLock<Arc<RecordingError>>,
    callback: Mutex<Option<Callback>>,
}

impl ErrorStorage {
    fn new(callback: impl FnOnce(Arc<RecordingError>) + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            error: OnceLock::new(),
            callback: Mutex::new(Some(Box::new(callback))),
        })
    }

    /// Stores `error`. Calls callback if store success.
    fn set(&self, error: RecordingError) {
        let error = Arc::new(error);

        if self.error.set(error.clone()).is_ok()
            && let Some(callback) = self.callback.lock().take()
        {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| callback(error)));
        };
    }

    fn get(&self) -> Option<Arc<RecordingError>> {
        self.error.get().cloned()
    }
}

/// A recorder handle.
pub struct Recorder {
    _stream: Stream, // kept alive here
    queue: Arc<Mutex<BufferQueue>>,
    error: Arc<ErrorStorage>,
}

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum StartRecorderError {
    #[snafu(transparent)]
    UnsupportedOsVersion {
        source: version::UnsupportedOSVersionError,
    },
    #[snafu(transparent)]
    StartStream { source: stream::StartStreamError },
    #[snafu(transparent)]
    SpawnEncoder { source: encoder::SpawnEncoderError },
}

impl Recorder {
    fn start(
        stream_config: StreamConfig,
        encoder_config: EncoderConfig,
        error_callback: impl FnOnce(Arc<RecordingError>) + Send + 'static,
    ) -> Result<Self, StartRecorderError> {
        version::is_supported()?;
        let error = ErrorStorage::new(error_callback);
        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let stream = Stream::start(stream_config, raw_tx, error.clone())?;
        let queue = encoder::spawn(encoder_config, raw_rx, error.clone())?;

        Ok(Self {
            _stream: stream,
            queue,
            error,
        })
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
#[non_exhaustive]
pub enum RecordingError {
    #[snafu(transparent)]
    StreamStopped { source: stream::StreamStoppedError },

    #[snafu(display("failed when appending buffer to the encoder"))]
    AppendBuffer { source: encoder::AppendBufferError },
}

impl GetRecordingError {
    pub fn into_unmuxed(self) -> Option<Unmuxed> {
        self.recording
    }
    pub fn reason(&self) -> &RecordingError {
        &self.reason
    }
}

impl Recorder {
    pub fn get(&self) -> Result<Option<Unmuxed>, GetRecordingError> {
        let recording = self.queue.lock().get();
        match self.error.get() {
            None => Ok(recording),
            Some(err) => Err(GetRecordingError {
                recording,
                reason: err,
            }),
        }
    }
}

pub mod version {
    use std::fmt::Display;

    #[derive(Debug)]
    struct OSVersion {
        major: u16,
        minor: u8,
        patch: u8,
    }

    impl Display for OSVersion {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_fmt(format_args!("{}.{}.{}", self.major, self.minor, self.patch))
        }
    }

    #[derive(Debug, snafu::Snafu)]
    #[snafu(display("macOS version {required} or later is required"))]
    pub struct UnsupportedOSVersionError {
        required: OSVersion,
    }

    /// A function used to check whether the environment is supported.
    ///
    /// Returns Ok(()) if the environment is supported
    pub(crate) fn is_supported() -> Result<(), UnsupportedOSVersionError> {
        snafu::ensure!(
            objc2::available!(macos = 14.0),
            UnsupportedOSVersionSnafu {
                required: OSVersion {
                    major: 14,
                    minor: 0,
                    patch: 0
                }
            }
        );
        Ok(())
    }
}
