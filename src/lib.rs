mod recorder;

// config
pub use recorder::{Channels, Codec, ContentFilter, RecorderConfig, RecorderConfigBuilder};

// recording
pub use recorder::{RawRecording, Recorder, RecorderError, is_supported};
