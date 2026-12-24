use std::{
    fmt::Debug,
    ops::Deref,
    ptr::NonNull,
    sync::{Arc, OnceLock},
};

use block2::RcBlock;
use nunny::NonEmpty;
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject};
use objc2_av_foundation::{
    AVAssetSegmentType, AVAssetWriter, AVAssetWriterDelegate, AVAssetWriterInput, AVAssetWriterStatus, AVFileTypeMPEG4,
    AVFileTypeProfileMPEG4AppleHLS, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMSampleBuffer, CMTime, kCMTimeIndefinite, kCMTimeZero};
use objc2_foundation::{NSData, NSError, NSObject, NSObjectProtocol};
use objc2_uniform_type_identifiers::UTType;
// FIXME(once_cell_try): swap once stabilized
use once_cell::unsync::OnceCell;
use parking_lot::Mutex;
use snafu::{IntoError, OptionExt};

use crate::recorder::shared::{self, MissingIdentifierError, SampleBufferKind, StatusError, SyncCMSampleBuffer};

type Result<T> = std::result::Result<T, MuxSampleError>;

#[derive(Debug, snafu::Snafu)]
pub struct MuxSampleError(InnerMuxSampleError);

#[derive(Debug, snafu::Snafu)]
enum InnerMuxSampleError {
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

    #[snafu(display("tried to let AVAssetWriter finish writing but the handler was dropped"))]
    FinishWritingHandlerDropped,
}

#[derive(Clone)]
pub struct Unmuxed {
    pub(crate) buffers: NonEmpty<Vec<SyncCMSampleBuffer>>,
}

impl Unmuxed {
    /// muxes raw frames into fMP4 bytes
    pub fn mux(self) -> Result<Muxed> {
        // writer state is autoreleased, but doesn't drop automatically in Rust,
        // leaks if the pool doesn't autorelease pop
        objc2::rc::autoreleasepool(|_| self.mux_in_autoreleasepool())
    }

    fn mux_in_autoreleasepool(self) -> Result<Muxed> {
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

        let (video_input_cell, audio_input_cell) = (OnceCell::new(), OnceCell::new());
        let input_and_buffers = InputAndBuffers::new(&video_input_cell, &audio_input_cell, self.buffers)?;

        unsafe {
            if let Some(video_input) = video_input_cell.get() {
                writer.addInput(video_input);
            }
            if let Some(audio_input) = audio_input_cell.get() {
                writer.addInput(audio_input);
            }

            writer.setOutputFileTypeProfile(Some(shared::get_identifier!(AVFileTypeProfileMPEG4AppleHLS)?));
            writer.setPreferredOutputSegmentInterval(kCMTimeIndefinite);
            writer.setDelegate(Some(ProtocolObject::from_ref(&*writer_output)));

            if !writer.startWriting() {
                return Err(StartWritingSnafu
                    .into_error(writer.error().unwrap_or_else(shared::missing_error))
                    .into());
            }
            writer.startSessionAtSourceTime(kCMTimeZero);
        }

        input_and_buffers.append_all(&writer)?;

        let (finish_tx, finish_rx) = std::sync::mpsc::sync_channel(1);
        unsafe {
            writer.finishWritingWithCompletionHandler(&RcBlock::new(move || {
                let _ = finish_tx.send(());
            }))
        };
        finish_rx.recv().map_err(|_| FinishWritingHandlerDroppedSnafu.build())?;

        if unsafe { writer.status() } == AVAssetWriterStatus::Failed {
            return Err(FinishWritingSnafu
                .into_error(unsafe { writer.error() }.unwrap_or_else(shared::missing_error))
                .into());
        }

        Ok(Muxed { data: segments.get()? })
    }
}

impl Debug for Unmuxed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size: usize = self.buffers.iter().map(|buf| buf.size()).sum();
        let first_pts = self.buffers.first().size();
        let last_pts = self.buffers.last().size();
        f.debug_struct("Unmuxed")
            .field("buffers", &self.buffers.len())
            .field("size", &size)
            .field("first_pts_secs", &first_pts)
            .field("last_pts_secs", &last_pts)
            .finish()
    }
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

impl Debug for Muxed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size: usize = self.data.iter().map(|data| data.size()).sum();
        f.debug_struct("Muxed")
            .field("size", &size)
            .field("segments", &self.data.len())
            .finish()
    }
}

struct InputAndBuffers<'a>(Vec<(&'a AVAssetWriterInput, SyncCMSampleBuffer)>);

impl<'a> InputAndBuffers<'a> {
    fn new(
        video_cell: &'a OnceCell<Retained<AVAssetWriterInput>>,
        audio_cell: &'a OnceCell<Retained<AVAssetWriterInput>>,
        buffers: NonEmpty<Vec<SyncCMSampleBuffer>>,
    ) -> Result<InputAndBuffers<'a>> {
        // Find earliest video pts (or earliest audio pts if no video buffers)
        let earliest_pts_overall = unsafe { buffers.first().as_ref().presentation_time_stamp() };
        let earliest_pts_video = buffers
            .iter()
            .filter(|buffer| buffer.kind == SampleBufferKind::Video)
            .map(|buffer| unsafe { buffer.as_ref().presentation_time_stamp() })
            .reduce(|min, this| unsafe { min.minimum(this) })
            .unwrap_or(earliest_pts_overall);
        let buffers = buffers.into_vec();

        let mut input_and_buffers = Vec::with_capacity(buffers.len());
        for buffer in buffers {
            // Rebase timestamps, make sure the first frame starts with video
            let Some(rebased_buffer) = Self::rebase_timestamp(&buffer.as_ref(), earliest_pts_video)?
                .map(|new_buffer| SyncCMSampleBuffer::new(new_buffer, buffer.kind))
            else {
                continue; // audio buffer with pts before first video pts
            };

            // Initialize writer inputs
            let input_cell = match rebased_buffer.kind {
                SampleBufferKind::Video => video_cell,
                SampleBufferKind::Audio => audio_cell,
            };

            let input = input_cell.get_or_try_init(|| Self::init_input(&rebased_buffer))?;

            input_and_buffers.push((input.deref(), rebased_buffer));
        }

        Ok(InputAndBuffers(input_and_buffers))
    }

    fn init_input(buffer: &SyncCMSampleBuffer) -> Result<Retained<AVAssetWriterInput>> {
        let format_description =
            unsafe { buffer.as_ref().format_description() }.context(GetCMFormatDescriptionSnafu)?;
        let media_type = match buffer.kind {
            SampleBufferKind::Video => unsafe { shared::get_identifier!(AVMediaTypeVideo) }?,
            SampleBufferKind::Audio => unsafe { shared::get_identifier!(AVMediaTypeAudio) }?,
        };
        let input = unsafe {
            AVAssetWriterInput::initWithMediaType_outputSettings_sourceFormatHint(
                AVAssetWriterInput::alloc(),
                media_type,
                None,
                Some(&format_description),
            )
        };
        Ok(input)
    }

    fn rebase_timestamp(buffer: &CMSampleBuffer, offset: CMTime) -> Result<Option<CFRetained<CMSampleBuffer>>> {
        if unsafe { buffer.presentation_time_stamp().compare(offset) < 0 } {
            return Ok(None);
        }

        let mut array_entries_needed = 0;
        let status = unsafe { buffer.sample_timing_info_array(0, std::ptr::null_mut(), &mut array_entries_needed) };
        StatusError::check("CMSampleBufferGetSampleInfoTimingArray", status)?;

        let mut timing_array = Vec::with_capacity(array_entries_needed as usize);
        let status = unsafe {
            buffer.sample_timing_info_array(array_entries_needed, timing_array.as_mut_ptr(), std::ptr::null_mut())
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
        let copied_sample_buffer =
            unsafe { CFRetained::from_raw(NonNull::new(sample_buffer_ptr).context(CreateCopiedCMSampleBufferSnafu)?) };
        Ok(Some(copied_sample_buffer))
    }

    fn append_all(self, writer: &AVAssetWriter) -> Result<()> {
        for (input, buffer) in self.0 {
            while unsafe { !input.isReadyForMoreMediaData() } {
                std::hint::spin_loop();
            }
            if unsafe { !input.appendSampleBuffer(&buffer.as_ref()) } {
                return Err(AppendSampleBufferSnafu
                    .into_error(unsafe { writer.error() }.unwrap_or_else(shared::missing_error))
                    .into());
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SegmentData(Retained<NSData>);

// SAFETY: Segment data is probably immutable.
unsafe impl Send for SegmentData {}
unsafe impl Sync for SegmentData {}

impl SegmentData {
    fn size(&self) -> usize {
        self.0.len()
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

    fn get(&self) -> Result<NonEmpty<Vec<SegmentData>>> {
        // At least one buffer existed, so this shouldn't be empty
        let mut vec = NonEmpty::<Vec<_>>::of(self.init_segment.get().context(GetWriterOutputSnafu)?.to_owned());
        vec.extend(self.separable_segments.lock().iter().map(|data| data.to_owned()));
        Ok(vec)
    }
}

impl Deref for SegmentData {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        // SAFETY: Segment data is probably immutable.
        unsafe { self.0.as_bytes_unchecked() }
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
        fn did_output(&self, writer: &AVAssetWriter, segment_data: &NSData, segment_type: AVAssetSegmentType) {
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
