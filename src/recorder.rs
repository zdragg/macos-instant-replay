pub(crate) mod config;
pub(crate) mod encoder;
pub(crate) mod error_storage;
pub(crate) mod picker;
pub(crate) mod shared;
pub(crate) mod stream;
pub(crate) mod writer;

use std::fmt::Debug;
use std::sync::Arc;

use objc2_core_media::CMClock;
use parking_lot::Mutex;

use crate::error::GetRecordingError;
use crate::recorder::config::{EncoderConfig, StreamConfig};
use crate::recorder::error_storage::{ErrorStorage, RecordingError};
use crate::recorder::writer::Unmuxed;
use crate::recorder::{encoder::BufferQueue, stream::Stream};

/// A recorder handle.
#[derive(Debug)]
pub struct Recorder {
    _stream: Stream, // kept alive here
    queue: Arc<Mutex<BufferQueue>>,
    error: Arc<ErrorStorage>,
}

#[derive(Debug, snafu::Snafu)]
pub struct StartRecorderError(InnerStartRecorderError);

#[derive(Debug, snafu::Snafu)]
enum InnerStartRecorderError {
    #[snafu(transparent)]
    UnsupportedOsVersion { source: version::UnsupportedOSVersionError },
    #[snafu(context(false), display("failed to start stream"))]
    StartStream { source: stream::StartStreamError },
    #[snafu(context(false), display("failed to spawn encoder"))]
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

impl Recorder {
    pub fn get(&self) -> Result<Option<Unmuxed>, GetRecordingError> {
        match self.error.get() {
            None => {
                // Stream hasn't errored.
                let now = unsafe { CMClock::host_time_clock().time().seconds() };
                let recording = self.queue.lock().get(now);
                Ok(recording)
            }
            Some((err, err_at)) => {
                // Stream errored at `err_at` seconds. Since the stream doesn't output frames
                // after error, we pretend we're at `err_at` seconds right now and get frames based
                // on this time.
                let recording = self.queue.lock().get(err_at);
                Err(GetRecordingError::new(recording, err))
            }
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
    pub(crate) struct UnsupportedOSVersionError {
        required: OSVersion,
    }

    /// A function used to check whether the environment is supported.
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
