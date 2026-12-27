use std::{
    fmt::Debug,
    ops::Deref,
    ptr::NonNull,
    sync::{Arc, OnceLock, mpsc::SyncSender},
};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use nunny::NonEmpty;
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject};
use objc2_av_foundation::{
    AVAssetSegmentType, AVAssetWriter, AVAssetWriterDelegate, AVAssetWriterInput, AVAssetWriterStatus, AVFileTypeMPEG4,
    AVFileTypeProfileMPEG4AppleHLS, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMSampleBuffer, CMSampleTimingInfo, CMTime, kCMTimeIndefinite, kCMTimeZero};
use objc2_foundation::{NSData, NSError, NSObject, NSObjectProtocol};
use objc2_uniform_type_identifiers::UTType;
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

    #[snafu(display("AVAssetWriter created no output video"))]
    GetWriterOutput,

    #[snafu(display("failed to get UTType from a type identifier"))]
    GetUTType,

    #[snafu(display("tried to append buffers to AVAssetWriter but the handler was dropped"))]
    AppendBufferHandlerDropped,

    #[snafu(display("AVAssetWriter failed to finish writing"))]
    FinishWriting { source: Retained<NSError> },

    #[snafu(display("tried to let AVAssetWriter finish writing but the handler was dropped"))]
    FinishWritingHandlerDropped,
}

#[derive(Clone)]
pub struct Unmuxed {
    pub(crate) audio_buffers: Vec<SyncCMSampleBuffer>,
    pub(crate) video_buffers: NonEmpty<Vec<SyncCMSampleBuffer>>,
    pub(crate) max_duration: f64,
    pub(crate) end_time: f64,
}

impl Unmuxed {
    /// muxes raw frames into fMP4 bytes
    pub fn mux(self) -> Result<Muxed> {
        // writer state is autoreleased, but doesn't drop automatically in Rust,
        // leaks if the pool doesn't autorelease pop
        objc2::rc::autoreleasepool(|_| self.mux_in_autoreleasepool())
    }

    fn mux_in_autoreleasepool(self) -> Result<Muxed> {
        let mut audio_in: Option<Retained<AVAssetWriterInput>> = None;
        let video_in = init_input(self.video_buffers.first(), SampleBufferKind::Video)?;

        // i spent an entire agonizing day fixing a bug that barely happens
        let long_idle_mode = unsafe { self.video_buffers.last().pts().seconds() } < self.end_time - self.max_duration;
        let (video_buffers, audio_buffers) = if long_idle_mode {
            println!("long idle mode");
            // The stream has gone idle for longer than the entire duration.
            // We will take the final video buffer and:
            // 1. change its pts to zero
            // 2. change its duration to max_duration
            // Then the final encoded frame will last for an entire video of length max_duration.

            let zero = unsafe { CMTime::with_seconds(0., 1_000_000_000) };
            let duration = unsafe { CMTime::with_seconds(self.max_duration, 1_000_000_000) };

            // Take, modify and keep only the first buffer, which is a keyframe. Since we're in long idle mode,
            // the discarded P-frames should make no noticeable changes to the keyframe.
            let buffer = modify_timestamp(self.video_buffers.first(), move |timing| {
                timing.presentationTimeStamp = zero;
                timing.decodeTimeStamp = zero;
                timing.duration = duration;
            })?;
            // no need to rebase video timestamps, since it's set to zero above
            let video_buffer = NonEmpty::<Vec<_>>::of(buffer);

            // rebase audio timestamps by the earliest audio timestamp
            let mut earliest_audio_pts: Option<CMTime> = None;
            let mut rebased_audio_bufs = Vec::with_capacity(self.audio_buffers.len());
            for buf in self.audio_buffers {
                let this_pts = buf.pts();
                let earliest_pts = *earliest_audio_pts.get_or_insert(this_pts);

                let rebase_by_earliest_audio_pts = move |timing: &mut CMSampleTimingInfo| {
                    timing.presentationTimeStamp = unsafe { timing.presentationTimeStamp.subtract(earliest_pts) };
                    timing.decodeTimeStamp = unsafe { timing.decodeTimeStamp.subtract(earliest_pts) };
                };

                let new_buf = modify_timestamp(&buf, rebase_by_earliest_audio_pts)?;
                if audio_in.is_none() {
                    audio_in = Some(init_input(&new_buf, SampleBufferKind::Audio)?);
                }
                rebased_audio_bufs.push(new_buf);
            }

            (video_buffer, rebased_audio_bufs)
        } else {
            // The stream was recently active, so it either:
            // - wasn't idle
            // - went idle close to end_time
            // Either way, we can take the final video buffer and set its duration to
            // `end_time - final_buffer_pts`
            // so the video lasts until `end_time`.

            let mut video_buffers = self.video_buffers;
            let end_time = unsafe { CMTime::with_seconds(self.end_time, 1_000_000_000) };
            *video_buffers.last_mut() = modify_timestamp(video_buffers.last(), move |timing| {
                timing.duration = unsafe {
                    end_time
                        .subtract(timing.presentationTimeStamp)
                        .maximum(CMTime::with_seconds(0., 1_000_000_000))
                };
            })?;

            let earliest_video_pts = video_buffers
                .iter_ne()
                .map(|buffer| buffer.pts())
                .reduce(|min, this| unsafe { min.minimum(this) });
            let rebase_by_earliest_video_pts = move |timing: &mut CMSampleTimingInfo| {
                timing.presentationTimeStamp = unsafe { timing.presentationTimeStamp.subtract(earliest_video_pts) };
                timing.decodeTimeStamp = unsafe { timing.decodeTimeStamp.subtract(earliest_video_pts) };
            };

            // rebase video timestamps
            // collecting to Result<Vec<_>> usually makes a lot of allocations, but here () is zero-sized
            video_buffers
                .iter_mut_ne()
                .map(|buf| {
                    *buf = modify_timestamp(&buf, rebase_by_earliest_video_pts)?;
                    Ok(())
                })
                .try_collect_vec::<(), MuxSampleError>()?;

            // rebase audio timestamps by the earliest *video* timestamp
            let mut rebased_audio_bufs = Vec::with_capacity(self.audio_buffers.len());
            for buf in self.audio_buffers {
                let this_pts = buf.pts();
                if unsafe { this_pts.compare(earliest_video_pts) } < 0 {
                    continue;
                }

                let new_buf = modify_timestamp(&buf, rebase_by_earliest_video_pts)?;
                if audio_in.is_none() {
                    audio_in = Some(init_input(&new_buf, SampleBufferKind::Audio)?);
                }
                rebased_audio_bufs.push(new_buf);
            }

            (video_buffers, rebased_audio_bufs)
        };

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

        unsafe {
            writer.addInput(&video_in);
            if let Some(audio_in) = audio_in.as_ref() {
                writer.addInput(&audio_in);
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

        let (append_tx, append_rx) = std::sync::mpsc::sync_channel(2);
        append_buffers(&video_in, SampleBufferKind::Video, video_buffers, append_tx.clone());
        if let Some(audio_in) = audio_in.as_ref() {
            append_buffers(audio_in, SampleBufferKind::Audio, audio_buffers, append_tx);
        }
        let success = append_rx.recv().map_err(|_| AppendBufferHandlerDroppedSnafu.build())?;
        if !success {
            writer_error(&writer)?;
        }
        if audio_in.is_some() {
            let success = append_rx.recv().map_err(|_| AppendBufferHandlerDroppedSnafu.build())?;
            if !success {
                writer_error(&writer)?;
            }
        }

        let (finish_tx, finish_rx) = std::sync::mpsc::sync_channel(1);
        unsafe {
            writer.finishWritingWithCompletionHandler(&RcBlock::new(move || {
                let _ = finish_tx.send(());
            }))
        };
        finish_rx.recv().map_err(|_| FinishWritingHandlerDroppedSnafu.build())?;
        writer_error(&writer)?;

        Ok(Muxed { data: segments.get()? })
    }
}

fn modify_timestamp(buffer: &SyncCMSampleBuffer, op: impl Fn(&mut CMSampleTimingInfo)) -> Result<SyncCMSampleBuffer> {
    let buffer = &buffer.0;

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
        op(timing);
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
    Ok(SyncCMSampleBuffer(copied_sample_buffer))
}

fn init_input(buffer: &SyncCMSampleBuffer, kind: SampleBufferKind) -> Result<Retained<AVAssetWriterInput>> {
    let format_description = unsafe { buffer.0.format_description() }.context(GetCMFormatDescriptionSnafu)?;
    let media_type = match kind {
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

fn append_buffers(
    input: &Retained<AVAssetWriterInput>,
    kind: SampleBufferKind,
    bufs: impl IntoIterator<Item = SyncCMSampleBuffer> + 'static,
    tx: SyncSender<bool>,
) {
    let kind = match kind {
        SampleBufferKind::Video => "video",
        SampleBufferKind::Audio => "audio",
    };

    let queue = DispatchQueue::new(
        &format!("macos-instant-replay AVAssetWriterInput {kind} queue"),
        DispatchQueueAttr::SERIAL,
    );

    unsafe {
        input.requestMediaDataWhenReadyOnQueue_usingBlock(&queue, &buffer_appender_block(input.clone(), bufs, tx))
    };
}

fn buffer_appender_block(
    input: Retained<AVAssetWriterInput>,
    bufs: impl IntoIterator<Item = SyncCMSampleBuffer> + 'static,
    tx: SyncSender<bool>,
) -> RcBlock<dyn Fn() + 'static> {
    let buf_iter = Mutex::new(bufs.into_iter());
    RcBlock::new(move || {
        while unsafe { input.isReadyForMoreMediaData() } {
            let Some(buf) = buf_iter.lock().next() else {
                unsafe { input.markAsFinished() };
                let _ = tx.send(true);
                break;
            };
            let success = unsafe { input.appendSampleBuffer(&buf.0) };
            if !success {
                unsafe { input.markAsFinished() };
                let _ = tx.send(false);
                break;
            }
        }
    })
}

fn writer_error(writer: &AVAssetWriter) -> Result<()> {
    if unsafe { writer.status() } == AVAssetWriterStatus::Failed {
        return Err(FinishWritingSnafu
            .into_error(unsafe { writer.error() }.unwrap_or_else(shared::missing_error))
            .into());
    }
    Ok(())
}

impl Debug for Unmuxed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size: usize = self.video_buffers.iter().map(|buf| buf.size()).sum();
        let first_pts = self.video_buffers.first().pts();
        let last_pts = self.video_buffers.last().pts();
        f.debug_struct("Unmuxed")
            .field("buffers", &self.video_buffers.len())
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
