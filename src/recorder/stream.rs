use std::{
    sync::{Arc, mpsc::Sender},
    time::Duration,
};

use block2::RcBlock;
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::Type;
use objc2_core_graphics::kCGColorSpaceSRGB;
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamErrorCode, SCStreamOutput,
    SCStreamOutputType,
};
use snafu::ResultExt;

use crate::recorder::{
    ErrorStorage, StreamConfig,
    shared::{self, SampleBufferKind, SyncCMSampleBuffer},
};

#[derive(Debug, snafu::Snafu)]
pub(crate) enum StartStreamError {
    #[snafu(display("adding stream output failed"))]
    AddStreamOutput { source: Retained<NSError> },

    #[snafu(display("starting stream capture failed"))]
    StartCapture { source: Retained<NSError> },

    #[snafu(display("tried to start stream capture but the handler was dropped"))]
    StartCaptureHandlerDropped,
}

#[derive(Debug)]
pub(crate) struct Stream {
    stream: SyncSCStream,
    _stream_output: Retained<StreamOutputHandler>,
    _stream_delegate: Retained<StreamDelegate>,
}

#[derive(Debug)]
struct SyncSCStream(Retained<SCStream>);

// SAFETY: All exposed operations interact with the stream through
// completion handlers, which are typically dispatched to async queues.
unsafe impl Send for SyncSCStream {}
unsafe impl Sync for SyncSCStream {}

impl SyncSCStream {
    fn start_capture(&self) -> Result<(), StartStreamError> {
        let (start_tx, start_rx) = std::sync::mpsc::sync_channel(1);
        unsafe {
            self.0
                .startCaptureWithCompletionHandler(Some(&RcBlock::new(move |error: *mut NSError| {
                    let result = Retained::retain(error).map_or(Ok(()), Err);
                    let _ = start_tx.send(result);
                })))
        };
        start_rx
            .recv()
            .map_err(|_| StartCaptureHandlerDroppedSnafu.build())?
            .context(StartCaptureSnafu)?;

        Ok(())
    }

    fn stop_capture(&self) {
        let (stop_tx, stop_rx) = std::sync::mpsc::sync_channel(1);
        unsafe {
            self.0
                .stopCaptureWithCompletionHandler(Some(&RcBlock::new(move |_error: *mut NSError| {
                    let _ = stop_tx.send(());
                })));
        }
        let _ = stop_rx.recv_timeout(Duration::from_secs(5));
    }
}

impl Stream {
    pub(crate) fn start(
        config: StreamConfig,
        raw_tx: Sender<(SyncCMSampleBuffer, SampleBufferKind)>,
        error: Arc<ErrorStorage>,
    ) -> Result<Self, StartStreamError> {
        let stream_config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            stream_config.setCaptureResolution(SCCaptureResolutionType::Best);
            stream_config.setColorSpaceName(kCGColorSpaceSRGB);
            stream_config.setWidth(config.width);
            stream_config.setHeight(config.height);
            stream_config.setPreservesAspectRatio(false);
            stream_config.setSampleRate(shared::AUDIO_SAMPLE_RATE as isize);
            stream_config.setCapturesAudio(config.captures_audio);
            stream_config.setShowsCursor(config.shows_cursor);
            stream_config.setExcludesCurrentProcessAudio(config.excludes_current_process_audio);
            stream_config.setMinimumFrameInterval(config.minimum_frame_interval);
            stream_config.setChannelCount(config.channel_count);
        };

        let stream_delegate = StreamDelegate::new(error);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &config.filter,
                &stream_config,
                Some(ProtocolObject::from_ref(&*stream_delegate)),
            )
        };

        let stream_output = StreamOutputHandler::new(raw_tx);
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*stream_output),
                    SCStreamOutputType::Screen,
                    None,
                )
                .context(AddStreamOutputSnafu)?;
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*stream_output),
                    SCStreamOutputType::Audio,
                    None,
                )
                .context(AddStreamOutputSnafu)?;
        }

        let stream = SyncSCStream(stream);
        stream.start_capture()?;

        Ok(Self {
            stream,
            _stream_output: stream_output,
            _stream_delegate: stream_delegate,
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stream.stop_capture();
    }
}

#[derive(Debug)]
struct StreamOutputHandlerIVars {
    raw_tx: Sender<(SyncCMSampleBuffer, SampleBufferKind)>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = StreamOutputHandlerIVars]
    #[derive(Debug)]
    struct StreamOutputHandler;

    unsafe impl NSObjectProtocol for StreamOutputHandler {}

    unsafe impl SCStreamOutput for StreamOutputHandler {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            self.handle_buffer(stream, sample_buffer, kind);
        }
    }
);

impl StreamOutputHandler {
    fn new(raw_tx: Sender<(SyncCMSampleBuffer, SampleBufferKind)>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamOutputHandlerIVars { raw_tx });
        unsafe { msg_send![super(this), init] }
    }

    fn handle_buffer(&self, stream: &SCStream, buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
        let kind = match kind {
            SCStreamOutputType::Screen => SampleBufferKind::Video,
            SCStreamOutputType::Audio => SampleBufferKind::Audio,
            _ => return,
        };
        if self
            .ivars()
            .raw_tx
            .send((SyncCMSampleBuffer(Type::retain(buffer)), kind))
            .is_err()
        {
            // the receiver in encoder has dropped, encoder has errored
            let (stop_tx, stop_rx) = std::sync::mpsc::sync_channel(1);
            unsafe {
                stream.stopCaptureWithCompletionHandler(Some(&RcBlock::new(move |_| {
                    let _ = stop_tx.send(());
                })))
            };
            let _ = stop_rx.recv();
        }
    }
}

#[derive(Debug)]
struct StreamDelegateIVars {
    error: Arc<ErrorStorage>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = StreamDelegateIVars]
    #[derive(Debug)]
    struct StreamDelegate;

    unsafe impl NSObjectProtocol for StreamDelegate {}

    unsafe impl SCStreamDelegate for StreamDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, stream: &SCStream, error: &NSError) {
            self.handle_stop(error);
        }
    }
);

///
#[derive(Debug, snafu::Snafu)]
pub(crate) enum StreamStoppedError {
    /// "When the error parameter has the code SCStreamErrorUserStopped, the user
    /// took an intentional action to cancel the stream. Treat errors of this type
    /// as expected and recoverable failures."
    ///
    /// [Apple's documentation](https://developer.apple.com/documentation/screencapturekit/scstreamdelegate/stream(_:didstopwitherror:)?language=objc)
    #[snafu(display("stream stopped by user"))]
    UserStopped { source: Retained<NSError> },

    #[snafu(display("stream cannot find the specified source to capture"))]
    NoCaptureSource { source: Retained<NSError> },

    #[snafu(display("stream failed"))]
    Failed { source: Retained<NSError> },
}

impl StreamDelegate {
    fn new(error: Arc<ErrorStorage>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamDelegateIVars { error });
        unsafe { msg_send![super(this), init] }
    }

    fn handle_stop(&self, error: &NSError) {
        let error = Message::retain(error);
        let error = match SCStreamErrorCode(error.code()) {
            SCStreamErrorCode::UserStopped => StreamStoppedError::UserStopped { source: error },
            SCStreamErrorCode::NoCaptureSource => StreamStoppedError::NoCaptureSource { source: error },
            _ => StreamStoppedError::Failed { source: error },
        };

        self.ivars().error.set(error);
    }
}
