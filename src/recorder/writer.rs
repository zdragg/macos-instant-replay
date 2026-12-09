use std::{
    cell::OnceCell,
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::Receiver,
    },
};

use objc2::{
    AnyThread, DefinedClass, Message, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_av_foundation::{
    AVAssetSegmentReport, AVAssetSegmentType, AVAssetWriter, AVAssetWriterDelegate,
    AVAssetWriterInput, AVFileTypeMPEG4, AVFileTypeProfileMPEG4AppleHLS, AVMediaTypeAudio,
    AVMediaTypeVideo, AVVideoAllowFrameReorderingKey, AVVideoCodecKey, AVVideoCodecTypeHEVC,
    AVVideoColorPrimaries_ITU_R_709_2, AVVideoColorPrimariesKey, AVVideoColorPropertiesKey,
    AVVideoCompressionPropertiesKey, AVVideoHeightKey, AVVideoTransferFunction_IEC_sRGB,
    AVVideoTransferFunctionKey, AVVideoWidthKey, AVVideoYCbCrMatrix_ITU_R_709_2,
    AVVideoYCbCrMatrixKey,
};
use objc2_avf_audio::{AVFormatIDKey, AVNumberOfChannelsKey, AVSampleRateKey};
use objc2_core_audio_types::kAudioFormatMPEG4AAC;
use objc2_core_media::{CMTime, CMTimeFlags, kCMTimeZero};
use objc2_foundation::{NSData, NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_uniform_type_identifiers::UTType;

use crate::recorder::SendSampleBuffer;

/// Starts the writer thread. The thread will block on the input and output frames
/// to the returned `Arc<Segments>`.
pub(super) fn spawn(
    buffer_rx: Receiver<SendSampleBuffer>,
    width: usize,
    height: usize,
    length_limit: usize,
) -> Arc<Segments> {
    let output = Arc::new(Segments::new(length_limit));
    let output2 = output.clone();
    std::thread::spawn(move || {
        let writer = Writer::new(width, height, output2);
        while let Ok(buffer) = buffer_rx.recv() {
            writer.feed(buffer);
        }
        // exit after sender drops
    });
    output
}

struct Writer {
    writer: OnceCell<Retained<AVAssetWriter>>,
    video_input: Retained<AVAssetWriterInput>,
    audio_input: Retained<AVAssetWriterInput>,
    writer_output: Retained<WriterOutput>,
}

impl Writer {
    fn new(width: usize, height: usize, segments: Arc<Segments>) -> Self {
        let writer_output = WriterOutput::new(segments);

        let video_settings = NSDictionary::<NSString, AnyObject>::from_slices(
            &unsafe {
                [
                    AVVideoCodecKey.unwrap(),
                    AVVideoWidthKey.unwrap(),
                    AVVideoHeightKey.unwrap(),
                    AVVideoCompressionPropertiesKey.unwrap(),
                    AVVideoColorPropertiesKey.unwrap(),
                ]
            },
            &[
                unsafe { AVVideoCodecTypeHEVC }.unwrap(),
                &NSNumber::new_usize(width),
                &NSNumber::new_usize(height),
                &NSDictionary::<NSString, AnyObject>::from_slices(
                    &[unsafe { AVVideoAllowFrameReorderingKey }.unwrap()],
                    &[&*NSNumber::new_bool(false)],
                ),
                // makes writer use SRGB
                &NSDictionary::<NSString, AnyObject>::from_slices(
                    &unsafe {
                        [
                            AVVideoColorPrimariesKey.unwrap(),
                            AVVideoTransferFunctionKey.unwrap(),
                            AVVideoYCbCrMatrixKey.unwrap(),
                        ]
                    },
                    &unsafe {
                        [
                            AVVideoColorPrimaries_ITU_R_709_2.unwrap(),
                            AVVideoTransferFunction_IEC_sRGB.unwrap(),
                            AVVideoYCbCrMatrix_ITU_R_709_2.unwrap(),
                        ]
                    },
                ),
            ],
        );
        let video_input = unsafe {
            AVAssetWriterInput::initWithMediaType_outputSettings(
                AVAssetWriterInput::alloc(),
                AVMediaTypeVideo.unwrap(),
                Some(&video_settings),
            )
        };
        let audio_settings = NSDictionary::<NSString, AnyObject>::from_slices(
            &unsafe {
                [
                    AVFormatIDKey.unwrap(),
                    AVSampleRateKey.unwrap(),
                    AVNumberOfChannelsKey.unwrap(),
                ]
            },
            &[
                &NSNumber::new_u32(kAudioFormatMPEG4AAC),
                &NSNumber::new_u32(48000), // SCStream default 48kHZ
                &NSNumber::new_u32(2),     // SCStream default 2 channels
            ],
        );
        let audio_input = unsafe {
            AVAssetWriterInput::initWithMediaType_outputSettings(
                AVAssetWriterInput::alloc(),
                AVMediaTypeAudio.unwrap(),
                Some(&audio_settings),
            )
        };
        unsafe {
            video_input.setExpectsMediaDataInRealTime(true);
            audio_input.setExpectsMediaDataInRealTime(true);
        }

        Self {
            writer: OnceCell::new(),
            video_input,
            audio_input,
            writer_output,
        }
    }

    fn feed(&self, buffer: SendSampleBuffer) {
        let writer = self
            .writer
            .get_or_init(|| self.init_writer(unsafe { buffer.presentation_time_stamp() }));

        let (buffer, input) = match buffer {
            SendSampleBuffer::Video(buffer) => (buffer, &self.video_input),
            SendSampleBuffer::Audio(buffer) => (buffer, &self.audio_input),
        };
        if unsafe { !input.isReadyForMoreMediaData() } {
            return;
        }

        let append_succeeded = unsafe { input.appendSampleBuffer(&buffer) };
        if !append_succeeded {
            panic!(
                "appending sample buffer to writer failed, writer status: {:?}, error: {:?}",
                unsafe { writer.status() },
                unsafe { writer.error() }
            );
        }
    }

    fn init_writer(&self, first_pts: CMTime) -> Retained<AVAssetWriter> {
        let writer = unsafe {
            AVAssetWriter::initWithContentType(
                AVAssetWriter::alloc(),
                &UTType::typeWithIdentifier(AVFileTypeMPEG4.unwrap()).unwrap(),
            )
        };
        unsafe {
            writer.addInput(&self.video_input);
            writer.addInput(&self.audio_input);
            writer.setPreferredOutputSegmentInterval(CMTime {
                value: 1,
                timescale: 1,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            });
            writer.setInitialSegmentStartTime(first_pts);
            writer.setOutputFileTypeProfile(Some(AVFileTypeProfileMPEG4AppleHLS.unwrap()));
            writer.setDelegate(Some(ProtocolObject::from_ref(&*self.writer_output)));
        };

        // Start writing!
        if unsafe { !writer.startWriting() } {
            // Start failed.
            panic!("writer failed to start writing, error: {:?}", unsafe {
                writer.error().unwrap().description()
            })
        }
        unsafe {
            // The CMTime sent as argument doesn't seem to do anything
            writer.startSessionAtSourceTime(kCMTimeZero);
        };

        writer
    }
}

#[derive(Clone)]
pub(super) struct SegmentData(Retained<NSData>);

// SAFETY: Segment data is probably immutable.
unsafe impl Send for SegmentData {}
unsafe impl Sync for SegmentData {}

impl AsRef<[u8]> for SegmentData {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: Segment data is probably immutable.
        unsafe { self.0.as_bytes_unchecked() }
    }
}

pub(super) struct Segments {
    init_segment: OnceLock<SegmentData>,
    separable_segments: Mutex<VecDeque<(SegmentData, CMTime)>>,
    generation: AtomicUsize,
    new_segment: Condvar,
    // How much video is kept in memory, in seconds.
    length_limit: usize,
}

impl Segments {
    pub(super) fn get(&self) -> Vec<SegmentData> {
        // Wait for the next segment to be outputted
        let mut separable_segments_guard = self.separable_segments.lock().unwrap();
        let current_gen = self.generation.load(Ordering::Relaxed);
        while current_gen == self.generation.load(Ordering::Relaxed) {
            separable_segments_guard = self.new_segment.wait(separable_segments_guard).unwrap();
        }

        let init_segment = self
            .init_segment
            .get()
            .expect("The init segment should exist at this point")
            .to_owned();
        let separable_segments = separable_segments_guard
            .iter()
            .map(|data| data.0.to_owned());
        let mut vec = vec![init_segment];
        vec.extend(separable_segments);

        vec
    }

    fn new(length_limit: usize) -> Self {
        Self {
            init_segment: OnceLock::new(),
            separable_segments: Mutex::new(VecDeque::new()),
            generation: AtomicUsize::new(0),
            new_segment: Condvar::new(),
            length_limit,
        }
    }

    fn insert_init_segment(&self, segment_data: SegmentData) {
        if self.init_segment.set(segment_data).is_err() {
            panic!("trying to insert init segment when it already exists");
        }
    }

    fn push_separable_segment(&self, segment_data: SegmentData, latest_pts: CMTime) {
        let mut guard = self.separable_segments.lock().unwrap();
        guard.push_back((segment_data, latest_pts));
        let pop_if_pts_smaller_than_this =
            unsafe { latest_pts.subtract(CMTime::with_seconds(self.length_limit as f64, 1i32)) };
        while guard
            .pop_front_if(|frame| unsafe { frame.1.compare(pop_if_pts_smaller_than_this) } < 0)
            .is_some()
        {
            // pop pop pop
        }

        self.generation.fetch_add(1, Ordering::Relaxed);

        // Dropping the guard must happen after the generation increment, or else:
        // this thread: push segment and drop guard
        // consumer thread: load generation, finds N
        // consumer thread: tries to get frame, so acquire guard
        // consumer thread: checks generation: generation is still N, prepare to sleep
        // this thread: N += 1 and notify_one()
        // consumer thread: NOT in sleep yet, so notify_one() does nothing.
        // consumer thread: goes to sleep until the next segment push wakes it up
        //
        // If the guard is dropped after the increment, then the
        // consumer thread cannot acquire lock before the generation variable
        // accurately reflects the true generation number.
        drop(guard);

        self.new_segment.notify_one();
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
        #[unsafe(method(assetWriter:didOutputSegmentData:segmentType:segmentReport:))]
        fn did_output(
            &self,
            writer: &AVAssetWriter,
            segment_data: &NSData,
            segment_type: AVAssetSegmentType,
            segment_report: Option<&AVAssetSegmentReport>,
        ) {
            let segments = &self.ivars().segments;
            let segment_data = SegmentData(segment_data.retain());
            match segment_type {
                AVAssetSegmentType::Initialization => {
                    segments.insert_init_segment(segment_data);
                }
                AVAssetSegmentType::Separable => {
                    let latest_pts = find_latest_pts(segment_report);
                    segments.push_separable_segment(segment_data, latest_pts);
                }
                _ => unreachable!(),
            }
        }
    }
);

impl WriterOutput {
    fn new(segments: Arc<Segments>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(WriterOutputIVars { segments });
        unsafe { msg_send![super(this), init] }
    }
}

fn find_latest_pts(report: Option<&AVAssetSegmentReport>) -> CMTime {
    let reports = unsafe {
        report
            .expect("separable segments should come with a report")
            .trackReports()
    };

    let media_type_video = unsafe { AVMediaTypeVideo.unwrap() };

    for report in reports {
        let media_type = unsafe { &*report.mediaType() };
        if media_type != media_type_video {
            continue;
        }
        let earliest_pts = unsafe { report.earliestPresentationTimeStamp() };

        // using bitflags here because "Do not test a time against [kCMTimeInvalid] using time == invalid"
        // <https://developer.apple.com/documentation/coremedia/cmtime/invalid>
        if !earliest_pts.flags.contains(CMTimeFlags::Valid) {
            panic!("segment report should contain valid presentation timestamp");
        }
        let duration = unsafe { report.duration() };
        if !duration.flags.contains(CMTimeFlags::Valid) {
            panic!("segment report should contain valid duration");
        }
        return unsafe { earliest_pts.add(duration) };
    }
    panic!("segment report should contain video track info")
}
