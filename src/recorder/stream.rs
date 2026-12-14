use std::sync::{Arc, OnceLock, mpsc::Sender};

use block2::RcBlock;
use objc2::{
    AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_core_foundation::Type;
use objc2_core_graphics::kCGColorSpaceSRGB;
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType,
};

use crate::recorder::{
    StreamConfig,
    common::{SampleBufferKind, SendSampleBuffer},
};

pub(super) struct Stream {
    stream: Retained<SCStream>,
    _stream_output_handler: Retained<StreamOutputHandler>,
    _stream_delegate: Retained<StreamDelegate>,
    error_storage: Arc<OnceLock<Retained<NSError>>>,
}

impl Stream {
    pub(super) fn start(
        config: StreamConfig<'_>,
        raw_tx: Sender<SendSampleBuffer>,
        error_storage: Arc<OnceLock<Retained<NSError>>>,
    ) -> Self {
        let stream_config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            stream_config.setCaptureResolution(SCCaptureResolutionType::Best);
            stream_config.setColorSpaceName(kCGColorSpaceSRGB);
            stream_config.setWidth(config.width);
            stream_config.setHeight(config.height);
            stream_config.setPreservesAspectRatio(false);
            stream_config.setCapturesAudio(config.captures_audio);
            stream_config.setShowsCursor(config.shows_cursor);
            stream_config.setShowMouseClicks(config.show_mouse_clicks);
            stream_config.setExcludesCurrentProcessAudio(config.excludes_current_process_audio);
            stream_config.setMinimumFrameInterval(config.minimum_frame_interval);
            stream_config.setChannelCount(config.channel_count);
        };

        let stream_delegate = StreamDelegate::new(error_storage.clone());
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                config.filter,
                &stream_config,
                Some(ProtocolObject::from_ref(&*stream_delegate)),
            )
        };

        // Add output handler
        let stream_output_handler = StreamOutputHandler::new(raw_tx);
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*stream_output_handler),
                    SCStreamOutputType::Screen,
                    None,
                )
                .unwrap();
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*stream_output_handler),
                    SCStreamOutputType::Audio,
                    None,
                )
                .unwrap();
        }

        // Start stream
        let block = RcBlock::new({
            let error_storage = error_storage.clone();
            move |error: *mut NSError| {
                if let Some(err) = unsafe { error.as_ref() } {
                    let _ = error_storage.set(Message::retain(err));
                }
            }
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&block)) };

        Self {
            stream,
            _stream_output_handler: stream_output_handler,
            _stream_delegate: stream_delegate,
            error_storage,
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let block = RcBlock::new({
            let error_storage = self.error_storage.clone();
            move |error: *mut NSError| {
                if let Some(err) = unsafe { error.as_ref() } {
                    let _ = error_storage.set(Message::retain(err));
                }
            }
        });
        unsafe {
            self.stream.stopCaptureWithCompletionHandler(Some(&block));
        }
    }
}

struct StreamOutputHandlerIVars {
    raw_tx: Sender<SendSampleBuffer>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = StreamOutputHandlerIVars]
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
            self.handle_buffer(sample_buffer, kind);
        }
    }
);

impl StreamOutputHandler {
    fn new(raw_tx: Sender<SendSampleBuffer>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamOutputHandlerIVars { raw_tx });
        unsafe { msg_send![super(this), init] }
    }

    fn handle_buffer(&self, buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
        let kind = match kind {
            SCStreamOutputType::Screen => SampleBufferKind::Video,
            SCStreamOutputType::Audio => SampleBufferKind::Audio,
            _ => unreachable!(),
        };
        self.ivars()
            .raw_tx
            .send(SendSampleBuffer {
                data: Type::retain(buffer),
                kind,
            })
            .expect("receiver dropped");
    }
}

struct StreamDelegateIVars {
    error_storage: Arc<OnceLock<Retained<NSError>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = StreamDelegateIVars]
    struct StreamDelegate;

    unsafe impl NSObjectProtocol for StreamDelegate {}

    unsafe impl SCStreamDelegate for StreamDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, stream: &SCStream, error: &NSError) {
            self.handle_stop(error);
        }
    }
);

impl StreamDelegate {
    fn new(error_storage: Arc<OnceLock<Retained<NSError>>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamDelegateIVars { error_storage });
        unsafe { msg_send![super(this), init] }
    }

    fn handle_stop(&self, error: &NSError) {
        // if error already set then don't care about the other errors
        let _ = self.ivars().error_storage.set(Message::retain(error));
    }
}
