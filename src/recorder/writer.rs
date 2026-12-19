use std::{
    fmt::Debug,
    ops::Deref,
    ptr::NonNull,
    sync::{Arc, OnceLock},
};

use block2::RcBlock;
use nunny::NonEmpty;
use objc2::{
    AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_av_foundation::{
    AVAssetSegmentType, AVAssetWriter, AVAssetWriterDelegate, AVAssetWriterInput,
    AVAssetWriterStatus, AVFileTypeMPEG4, AVFileTypeProfileMPEG4AppleHLS, AVMediaTypeAudio,
    AVMediaTypeVideo,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMSampleBuffer, CMTime, kCMTimeIndefinite, kCMTimeZero};
use objc2_foundation::{NSData, NSError, NSObject, NSObjectProtocol};
use objc2_uniform_type_identifiers::UTType;
use parking_lot::Mutex;
use snafu::{IntoError, OptionExt};

use crate::recorder::shared::{
    self, MissingIdentifierError, SampleBufferKind, StatusError, SyncCMSampleBuffer,
};

#[derive(Debug, snafu::Snafu)]
#[non_exhaustive]
pub enum MuxSampleError {
    #[snafu(transparent)]
    Status { source: StatusError },

    #[snafu(transparent)]
    MissingIdentifier { source: MissingIdentifierError },

    #[snafu(display("copied CMSampleBuffer is missing after creation"))]
    CreateCopiedCMSampleBuffer,

    #[snafu(display("failed to get CMFormatDescription from CMSampleBuffer"))]
    GetCMFormatDescription,

    #[snafu(display("AVAssetWriter failed to start writing"))]
    StartWriting { source: Retained<NSError> },

    #[snafu(display("AVAssetWriterInput failed to append CMSampleBuffer"))]
    AppendSampleBuffer { source: Retained<NSError> },

    #[snafu(display("AVAssetWriter created no output video"))]
    GetWriterOutput,

    #[snafu(display("failed to get UTType from a type identifier"))]
    GetUTType,

    #[snafu(display("AVAssetWriter failed to finish writing"))]
    FinishWriting { source: Retained<NSError> },
}

#[derive(Clone, Debug)]
pub struct Unmuxed {
    pub(crate) buffers: NonEmpty<Vec<SyncCMSampleBuffer>>,
}

#[derive(Clone)]
pub struct Muxed {
    data: NonEmpty<Vec<SegmentData>>,
}

impl Muxed {
    pub fn get(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.data.iter().map(SegmentData::deref)
    }
}

impl Unmuxed {
    /// muxes raw frames into fMP4 bytes
    pub fn mux(self) -> Result<Muxed, MuxSampleError> {
        // writer state is autoreleased, but doesn't drop automatically in Rust,
        // leaks if the pool doesn't autorelease pop
        objc2::rc::autoreleasepool(|_| self.mux_in_autoreleasepool())
    }

    fn mux_in_autoreleasepool(self) -> Result<Muxed, MuxSampleError> {
        let writer = unsafe {
            AVAssetWriter::initWithContentType(
                AVAssetWriter::alloc(),
                UTType::typeWithIdentifier(shared::get_identifier!(AVFileTypeMPEG4)?)
                    .context(GetUTTypeSnafu)?
                    .deref(),
            )
        };

        let segments = Arc::new(Segments::new());
        let writer_output = WriterOutput::new(segments.clone());

        let (video_input, audio_input) = (video_input(&self.buffers)?, audio_input(&self.buffers)?);

        unsafe {
            if let Some(video_input) = video_input.as_ref() {
                writer.addInput(video_input);
            };
            if let Some(audio_input) = audio_input.as_ref() {
                writer.addInput(audio_input);
            };
            writer.setOutputFileTypeProfile(Some(shared::get_identifier!(
                AVFileTypeProfileMPEG4AppleHLS
            )?));
            writer.setPreferredOutputSegmentInterval(kCMTimeIndefinite);
            writer.setDelegate(Some(ProtocolObject::from_ref(&*writer_output)));
        }

        if unsafe { !writer.startWriting() } {
            return Err(StartWritingSnafu
                .into_error(unsafe { writer.error() }.unwrap_or_else(shared::missing_error)));
        }
        unsafe {
            writer.startSessionAtSourceTime(kCMTimeZero);
        };

        let earliest_pts = self
            .buffers
            .iter()
            .filter(|buf| buf.kind == SampleBufferKind::Video)
            .map(|buf| unsafe { buf.presentation_time_stamp() })
            .reduce(|min, this| unsafe { min.minimum(this) })
            .unwrap_or(unsafe { self.buffers.first().presentation_time_stamp() });

        let buffers_with_rebased_timestamp = self
            .buffers
            .iter()
            .filter(|buf| unsafe { buf.presentation_time_stamp().compare(earliest_pts) >= 0 })
            .map(|buf| {
                let result: Result<SyncCMSampleBuffer, MuxSampleError> = Ok(SyncCMSampleBuffer {
                    data: rebase_timestamp(buf, earliest_pts)?,
                    kind: buf.kind,
                });
                result
            });

        // audio_input exists if at least one audio buffer exists, same for video
        // therefore it is safe to unwrap
        for buffer in buffers_with_rebased_timestamp {
            let buffer = buffer?;
            let input = match buffer.kind {
                SampleBufferKind::Audio => audio_input.as_ref().unwrap(),
                SampleBufferKind::Video => video_input.as_ref().unwrap(),
            };
            while unsafe { !input.isReadyForMoreMediaData() } {
                std::hint::spin_loop();
            }
            if unsafe { !input.appendSampleBuffer(&buffer) } {
                return Err(AppendSampleBufferSnafu
                    .into_error(unsafe { writer.error() }.unwrap_or_else(shared::missing_error)));
            }
        }

        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let block = RcBlock::new(move || {
            done_tx.send(()).unwrap();
        });
        unsafe { writer.finishWritingWithCompletionHandler(&block) };
        done_rx.recv().unwrap();

        if unsafe { writer.status() } == AVAssetWriterStatus::Failed {
            return Err(FinishWritingSnafu
                .into_error(unsafe { writer.error() }.unwrap_or_else(shared::missing_error)));
        }

        Ok(Muxed {
            data: segments.get()?,
        })
    }
}

fn rebase_timestamp(
    buffer: &CMSampleBuffer,
    offset: CMTime,
) -> Result<CFRetained<CMSampleBuffer>, MuxSampleError> {
    let mut array_entries_needed = 0;
    let status = unsafe {
        buffer.sample_timing_info_array(0, std::ptr::null_mut(), &mut array_entries_needed)
    };
    StatusError::check("CMSampleBufferGetSampleInfoTimingArray", status)?;

    let mut timing_array = Vec::with_capacity(array_entries_needed as usize);
    let status = unsafe {
        buffer.sample_timing_info_array(
            array_entries_needed,
            timing_array.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    StatusError::check("CMSampleBufferGetSampleInfoTimingArray", status)?;
    unsafe { timing_array.set_len(array_entries_needed as usize) };

    for timing in &mut timing_array {
        unsafe {
            timing.decodeTimeStamp = timing.decodeTimeStamp.subtract(offset);
            timing.presentationTimeStamp = timing.presentationTimeStamp.subtract(offset);
        }
    }

    let mut sample_buffer_ptr = std::ptr::null_mut();
    let status = unsafe {
        CMSampleBuffer::create_copy_with_new_timing(
            None,
            buffer,
            array_entries_needed,
            timing_array.as_ptr(),
            NonNull::from_mut(&mut sample_buffer_ptr),
        )
    };
    StatusError::check("CMSampleBufferCreateCopyWithNewTiming", status)?;

    // create rule
    let copied_sample_buffer = unsafe {
        CFRetained::from_raw(
            NonNull::new(sample_buffer_ptr).context(CreateCopiedCMSampleBufferSnafu)?,
        )
    };
    Ok(copied_sample_buffer)
}

fn video_input(
    buffers: &[SyncCMSampleBuffer],
) -> Result<Option<Retained<AVAssetWriterInput>>, MuxSampleError> {
    let Some(buffer) = buffers
        .iter()
        .find(|buffer| matches!(buffer.kind, SampleBufferKind::Video))
    else {
        return Ok(None);
    };
    let format_description =
        unsafe { buffer.format_description() }.context(GetCMFormatDescriptionSnafu)?;
    // SAFETY: output_settings is None.
    let video_input = unsafe {
        AVAssetWriterInput::initWithMediaType_outputSettings_sourceFormatHint(
            AVAssetWriterInput::alloc(),
            shared::get_identifier!(AVMediaTypeVideo)?,
            None,
            Some(&format_description),
        )
    };
    Ok(Some(video_input))
}

fn audio_input(
    buffers: &[SyncCMSampleBuffer],
) -> Result<Option<Retained<AVAssetWriterInput>>, MuxSampleError> {
    let Some(buffer) = buffers
        .iter()
        .find(|buffer| matches!(buffer.kind, SampleBufferKind::Audio))
    else {
        return Ok(None);
    };
    let format_description =
        unsafe { buffer.format_description() }.context(GetCMFormatDescriptionSnafu)?;
    // SAFETY: output_settings is None.
    let audio_input = unsafe {
        AVAssetWriterInput::initWithMediaType_outputSettings_sourceFormatHint(
            AVAssetWriterInput::alloc(),
            shared::get_identifier!(AVMediaTypeAudio)?,
            None,
            Some(&format_description),
        )
    };
    Ok(Some(audio_input))
}

#[derive(Clone)]
struct SegmentData(Retained<NSData>);

// SAFETY: Segment data is probably immutable.
unsafe impl Send for SegmentData {}
unsafe impl Sync for SegmentData {}

impl Deref for SegmentData {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        // SAFETY: Segment data is probably immutable.
        unsafe { self.0.as_bytes_unchecked() }
    }
}

struct Segments {
    init_segment: OnceLock<SegmentData>,
    separable_segments: Mutex<Vec<SegmentData>>,
}

impl Segments {
    fn new() -> Self {
        Self {
            init_segment: OnceLock::new(),
            separable_segments: Mutex::new(vec![]),
        }
    }

    fn insert_init_segment(&self, segment_data: SegmentData) {
        let _ = self.init_segment.set(segment_data);
    }

    fn push_separable_segment(&self, segment_data: SegmentData) {
        let mut guard = self.separable_segments.lock();
        guard.push(segment_data);
    }

    fn get(&self) -> Result<NonEmpty<Vec<SegmentData>>, MuxSampleError> {
        // At least one buffer existed, so this shouldn't be empty
        let mut vec = NonEmpty::<Vec<_>>::of(
            self.init_segment
                .get()
                .context(GetWriterOutputSnafu)?
                .to_owned(),
        );
        vec.extend(
            self.separable_segments
                .lock()
                .iter()
                .map(|data| data.to_owned()),
        );
        Ok(vec)
    }
}

struct WriterOutputIVars {
    segments: Arc<Segments>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = WriterOutputIVars]
    struct WriterOutput;

    unsafe impl NSObjectProtocol for WriterOutput {}

    unsafe impl AVAssetWriterDelegate for WriterOutput {
        #[unsafe(method(assetWriter:didOutputSegmentData:segmentType:))]
        fn did_output(
            &self,
            writer: &AVAssetWriter,
            segment_data: &NSData,
            segment_type: AVAssetSegmentType,
        ) {
            self.handle_output(segment_data, segment_type);
        }
    }
);

impl WriterOutput {
    fn new(segments: Arc<Segments>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(WriterOutputIVars { segments });
        unsafe { msg_send![super(this), init] }
    }

    fn handle_output(&self, segment_data: &NSData, segment_type: AVAssetSegmentType) {
        let segments = &self.ivars().segments;
        let segment_data = SegmentData(segment_data.retain());
        match segment_type {
            AVAssetSegmentType::Initialization => {
                segments.insert_init_segment(segment_data);
            }
            AVAssetSegmentType::Separable => {
                segments.push_separable_segment(segment_data);
            }
            _ => {} // do nothing in case apple adds a new type
        }
    }
}
