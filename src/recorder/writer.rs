use std::{
    ops::Deref,
    ptr::NonNull,
    sync::{Arc, Mutex, OnceLock},
};

use block2::RcBlock;
use objc2::{
    AnyThread, DefinedClass, Message, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_av_foundation::{
    AVAssetSegmentType, AVAssetWriter, AVAssetWriterDelegate, AVAssetWriterInput, AVFileTypeMPEG4,
    AVFileTypeProfileMPEG4AppleHLS, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags, kCMTimeIndefinite, kCMTimeZero};
use objc2_foundation::{NSData, NSObject, NSObjectProtocol};
use objc2_uniform_type_identifiers::UTType;

use crate::recorder::common::{SampleBufferKind, SendSampleBuffer};

pub struct RawRecording {
    pub(super) buffers: Vec<SendSampleBuffer>,
}

impl RawRecording {
    /// muxes raw frames into fMP4 bytes, returns `None` if no frames
    pub fn mux(self) -> Option<Vec<impl Deref<Target = [u8]>>> {
        // writer state is autoreleased, but doesn't drop automatically in Rust,
        // leaks if the pool doesn't autorelease pop
        objc2::rc::autoreleasepool(|_| self.mux_in_autoreleasepool())
    }

    fn mux_in_autoreleasepool(self) -> Option<Vec<impl Deref<Target = [u8]>>> {
        let writer = unsafe {
            AVAssetWriter::initWithContentType(
                AVAssetWriter::alloc(),
                &UTType::typeWithIdentifier(AVFileTypeMPEG4.unwrap()).unwrap(),
            )
        };

        let segments = Arc::new(Segments::new());
        let writer_output = WriterOutput::new(segments.clone());

        let (video_input, audio_input) =
            match (video_input(&self.buffers), audio_input(&self.buffers)) {
                (None, None) => return None,
                (a, b) => (a, b),
            };

        unsafe {
            if let Some(video_input) = video_input.as_ref() {
                writer.addInput(&video_input);
            };
            if let Some(audio_input) = audio_input.as_ref() {
                writer.addInput(&audio_input);
            };
            writer.setOutputFileTypeProfile(Some(AVFileTypeProfileMPEG4AppleHLS.unwrap()));
            writer.setPreferredOutputSegmentInterval(kCMTimeIndefinite);
            writer.setDelegate(Some(ProtocolObject::from_ref(&*writer_output)));
        }

        if unsafe { !writer.startWriting() } {
            // Start failed.
            panic!(
                "appending sample buffer to writer failed, writer status: {:?}, error: {:?}",
                unsafe { writer.status() },
                unsafe { writer.error().unwrap().description() }
            );
        }
        unsafe {
            writer.startSessionAtSourceTime(kCMTimeZero);
        };

        let earliest_video_keyframe_pts = find_earliest_video_pts(&self.buffers);
        let buffers_with_rebased_timestamp = self.buffers.iter().filter_map(|buf| {
            let buffer_too_early = unsafe {
                buf.presentation_time_stamp()
                    .compare(earliest_video_keyframe_pts)
            } < 0;
            (!buffer_too_early).then_some(SendSampleBuffer {
                data: rebase_timestamp(buf, earliest_video_keyframe_pts),
                kind: buf.kind,
            })
        });

        // audio_input exists if at least one audio buffer exists, same for video
        // therefore it is safe to unwrap
        for buffer in buffers_with_rebased_timestamp {
            let input = match buffer.kind {
                SampleBufferKind::Audio => audio_input.as_ref().unwrap(),
                SampleBufferKind::Video => video_input.as_ref().unwrap(),
            };
            while unsafe { !input.isReadyForMoreMediaData() } {
                std::hint::spin_loop();
            }
            let success = unsafe { input.appendSampleBuffer(&buffer) };
            if !success {
                panic!(
                    "appending sample buffer to writer failed, writer status: {:?}, error: {:?}",
                    unsafe { writer.status() },
                    unsafe { writer.error().unwrap().description() }
                );
            }
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        unsafe {
            writer.finishWritingWithCompletionHandler(&RcBlock::new(move || {
                done_tx.send(()).unwrap();
            }))
        };
        done_rx.recv().unwrap();
        segments.get()
    }
}

fn find_earliest_video_pts(buffers: &[SendSampleBuffer]) -> CMTime {
    buffers
        .iter()
        .filter_map(|buf| unsafe {
            if !matches!(buf.kind, SampleBufferKind::Video) {
                return None;
            };
            Some(buf.presentation_time_stamp())
        })
        .reduce(|min, this| unsafe { min.minimum(this) })
        .unwrap_or(CMTime {
            value: 0,
            timescale: 1,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        })
}

fn rebase_timestamp(buffer: &CMSampleBuffer, offset: CMTime) -> CFRetained<CMSampleBuffer> {
    let mut array_entries_needed = 0;
    let status = unsafe {
        buffer.sample_timing_info_array(0, std::ptr::null_mut(), &mut array_entries_needed)
    };
    assert_eq!(status, 0);

    let mut timing_array = Vec::with_capacity(array_entries_needed as usize);
    let status = unsafe {
        buffer.sample_timing_info_array(
            array_entries_needed,
            timing_array.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(status, 0);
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
    assert_eq!(status, 0);

    // create rule
    unsafe { CFRetained::from_raw(NonNull::new(sample_buffer_ptr).unwrap()) }
}

fn video_input(buffers: &[SendSampleBuffer]) -> Option<Retained<AVAssetWriterInput>> {
    let buffer = buffers
        .iter()
        .find(|buffer| matches!(buffer.kind, SampleBufferKind::Video))?;
    let format_description = unsafe { buffer.format_description() }.unwrap();
    // SAFETY: output_settings is None.
    let video_input = unsafe {
        AVAssetWriterInput::initWithMediaType_outputSettings_sourceFormatHint(
            AVAssetWriterInput::alloc(),
            AVMediaTypeVideo.unwrap(),
            None,
            Some(&format_description),
        )
    };
    Some(video_input)
}

fn audio_input(buffers: &[SendSampleBuffer]) -> Option<Retained<AVAssetWriterInput>> {
    let buffer = buffers
        .iter()
        .find(|buffer| matches!(buffer.kind, SampleBufferKind::Audio))?;
    let format_description = unsafe { buffer.format_description() }.unwrap();
    // SAFETY: output_settings is None.
    let audio_input = unsafe {
        AVAssetWriterInput::initWithMediaType_outputSettings_sourceFormatHint(
            AVAssetWriterInput::alloc(),
            AVMediaTypeAudio.unwrap(),
            None,
            Some(&format_description),
        )
    };
    Some(audio_input)
}

#[derive(Clone, Debug)]
pub(super) struct SegmentData(Retained<NSData>);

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

#[derive(Debug)]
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
        if self.init_segment.set(segment_data).is_err() {
            panic!("trying to insert init segment when it already exists");
        }
    }

    fn push_separable_segment(&self, segment_data: SegmentData) {
        let mut guard = self.separable_segments.lock().unwrap();
        guard.push(segment_data);
    }

    fn get(&self) -> Option<Vec<SegmentData>> {
        let mut vec = vec![self.init_segment.get()?.to_owned()];
        vec.extend(
            self.separable_segments
                .lock()
                .unwrap()
                .iter()
                .map(|data| data.to_owned()),
        );
        Some(vec)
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
            _ => unreachable!(),
        }
    }
}
