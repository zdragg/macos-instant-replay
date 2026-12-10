use std::{
    cell::{Cell, OnceCell},
    collections::VecDeque,
    os::raw::c_void,
    ptr::NonNull,
    sync::{Arc, Mutex, mpsc::Receiver},
};

use block2::RcBlock;
use objc2::{AnyThread, rc::Retained};
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioCompressedBuffer, AVAudioConverter, AVAudioConverterInputStatus,
    AVAudioConverterOutputStatus, AVAudioFormat, AVAudioPCMBuffer, AVFormatIDKey,
};
use objc2_core_audio_types::kAudioFormatMPEG4AAC;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, Type,
};
use objc2_core_media::{
    CMAudioFormatDescription, CMAudioFormatDescriptionCreate,
    CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer, CMSampleBuffer, CMTime,
    CMTimeFlags, CMTimeRoundingMethod, kCMSampleAttachmentKey_NotSync, kCMTimeInvalid,
    kCMVideoCodecType_HEVC,
};
use objc2_foundation::{NSMutableCopying, NSNumber};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AllowOpenGOP,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
};

use crate::recorder::{SendSampleBuffer, writer::RawRecording};

pub(super) fn spawn(
    width: usize,
    height: usize,
    buffer_duration: f64,
    raw_rx: Receiver<SendSampleBuffer>,
) -> Arc<Mutex<BufferQueue>> {
    let queue = Arc::new(Mutex::new(BufferQueue::new(buffer_duration)));

    std::thread::spawn({
        let queue1 = queue.clone();
        let queue2 = queue.clone();
        move || {
            let audio_encoder = AudioEncoder::new(queue1);
            let video_encoder = VideoEncoder::new(width, height, queue2);
            while let Ok(buffer) = raw_rx.recv() {
                match buffer {
                    SendSampleBuffer::Audio(buffer) => audio_encoder.encode(&buffer),
                    SendSampleBuffer::Video(buffer) => video_encoder.encode(&buffer),
                }
            }
            // exit after sender drops
        }
    });
    queue
}

struct VideoEncoder {
    session: CFRetained<VTCompressionSession>,
    queue_ptr: *const Mutex<BufferQueue>,
}

impl VideoEncoder {
    fn new(width: usize, height: usize, queue: Arc<Mutex<BufferQueue>>) -> Self {
        unsafe extern "C-unwind" fn on_encoded(
            queue_ptr: *mut c_void,
            _frame_refcon: *mut c_void,
            status: i32, // OSStatus is an alias for i32
            _flags: VTEncodeInfoFlags,
            frame: *mut CMSampleBuffer,
        ) {
            assert_eq!(status, 0, "frame encoding failed ({status})");
            let frame = match NonNull::new(frame) {
                Some(frame) => unsafe { CFRetained::retain(frame) },
                None => {
                    // frame was dropped
                    return;
                }
            };

            let num_samples = unsafe { frame.num_samples() };
            assert_eq!(
                num_samples, 1,
                "expected 1 media sample in CMSampleBuffer, found {num_samples}"
            );

            let queue: &Mutex<BufferQueue> = unsafe { &*(queue_ptr.cast()) };
            queue.lock().unwrap().push(SendSampleBuffer::Video(frame));
        }

        let queue_ptr = Arc::into_raw(queue);

        // Setup compression session
        let mut session_ptr = std::ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kCMVideoCodecType_HEVC,
                None,
                None,
                None,
                Some(on_encoded),
                queue_ptr.cast_mut().cast(),
                NonNull::from_mut(&mut session_ptr),
            )
        };
        assert_eq!(status, 0, "VTCompressionSession creation failed ({status})");
        let Some(nonnull_session_ptr) = NonNull::new(session_ptr) else {
            panic!("VTCompressionSession creation failed")
        };
        let session = unsafe { CFRetained::from_raw(nonnull_session_ptr) };

        unsafe {
            // Maximum 1 second between keyframes
            VTSessionSetProperty(
                &session,
                kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                Some(&CFNumber::new_i32(1)),
            );

            // Only allow frames to reference the latest keyframe
            VTSessionSetProperty(
                &session,
                kVTCompressionPropertyKey_AllowOpenGOP,
                Some(CFBoolean::new(false)),
            );

            // Keep pts and dts in sync
            VTSessionSetProperty(
                &session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                Some(CFBoolean::new(false)),
            );
        }

        VideoEncoder { session, queue_ptr }
    }

    fn encode(&self, buffer: &CMSampleBuffer) {
        let Some(cv_buffer) = (unsafe { buffer.image_buffer() }) else {
            return;
        };

        let status = unsafe {
            self.session.encode_frame(
                &cv_buffer,
                buffer.presentation_time_stamp(),
                buffer.duration(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(status, 0, "frame encoding failed ({status})");
    }
}

struct AudioEncoder {
    queue: Arc<Mutex<BufferQueue>>,
    first_sample_init: OnceCell<FirstSampleInit>,
}

impl AudioEncoder {
    fn new(queue: Arc<Mutex<BufferQueue>>) -> Self {
        Self {
            queue,
            first_sample_init: OnceCell::new(),
        }
    }

    fn encode(&self, buffer: &CMSampleBuffer) {
        let FirstSampleInit {
            converter,
            input_buffer,
            input_frame_count,
            output_buffer,
            output_format_description,
            pts_counter,
        } = self
            .first_sample_init
            .get_or_init(|| FirstSampleInit::init(buffer));

        let status = unsafe {
            buffer.copy_pcm_data_into_audio_buffer_list(
                0,
                (*input_frame_count).try_into().unwrap(),
                input_buffer.mutableAudioBufferList(),
            )
        };
        assert_eq!(
            status, 0,
            "copying pcm data to audio buffer list failed ({status})"
        );

        let input_buffer_ptr: *mut AVAudioBuffer = Retained::as_ptr(input_buffer).cast_mut().cast();
        let buffer_inserted = Cell::new(false);

        let input_block = RcBlock::new(
            move |_packet_count: u32,
                  out_status: NonNull<AVAudioConverterInputStatus>|
                  -> *mut AVAudioBuffer {
                if buffer_inserted.get() {
                    unsafe { out_status.write(AVAudioConverterInputStatus::NoDataNow) };
                    std::ptr::null_mut()
                } else {
                    unsafe { out_status.write(AVAudioConverterInputStatus::HaveData) };
                    buffer_inserted.set(true);
                    input_buffer_ptr
                }
            },
        );

        let status = unsafe {
            converter.convertToBuffer_error_withInputFromBlock(
                output_buffer,
                None,
                RcBlock::as_ptr(&input_block),
            )
        };

        match status {
            AVAudioConverterOutputStatus::HaveData => {
                // continue
            }
            AVAudioConverterOutputStatus::InputRanDry => {
                // The output buffer has capacity of 1, so if input
                // couldn't fulfill the request, there is nothing in
                // the output buffer.
                return;
            }
            AVAudioConverterOutputStatus::EndOfStream => {
                unreachable!();
            }
            AVAudioConverterOutputStatus::Error => {
                panic!("audio conversion failed");
            }
            _ => {
                unreachable!();
            }
        }

        let mut block_buffer_ptr = std::ptr::null_mut();
        let byte_length = unsafe { output_buffer.byteLength() } as usize;
        let status = unsafe {
            CMBlockBuffer::create_with_memory_block(
                None,
                std::ptr::null_mut(),
                byte_length,
                None,
                std::ptr::null(),
                0,
                byte_length,
                0,
                NonNull::from_mut(&mut block_buffer_ptr),
            )
        };
        assert_eq!(0, status);
        let block_buffer = unsafe { &*block_buffer_ptr };

        let status = unsafe {
            CMBlockBuffer::replace_data_bytes(output_buffer.data(), block_buffer, 0, byte_length)
        };
        assert_eq!(0, status);

        let next = CMTime {
            value: pts_counter.get(),
            timescale: 48000,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        };
        pts_counter.update(|v| v + 1024);

        let mut sample_buffer_ptr = std::ptr::null_mut();
        let status = unsafe {
            CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                block_buffer,
                output_format_description,
                output_buffer.packetCount() as isize,
                next,
                output_buffer.packetDescriptions(),
                NonNull::from_mut(&mut sample_buffer_ptr),
            )
        };
        assert_eq!(0, status);
        let sample_buffer =
            unsafe { CFRetained::from_raw(NonNull::new(sample_buffer_ptr).unwrap()) };
        self.queue
            .lock()
            .unwrap()
            .push(SendSampleBuffer::Audio(sample_buffer));
    }
}

struct FirstSampleInit {
    converter: Retained<AVAudioConverter>,
    input_buffer: Retained<AVAudioPCMBuffer>,
    input_frame_count: isize,
    output_buffer: Retained<AVAudioCompressedBuffer>,
    output_format_description: CFRetained<CMAudioFormatDescription>,
    pts_counter: Cell<i64>,
}

impl FirstSampleInit {
    fn init(buffer: &CMSampleBuffer) -> FirstSampleInit {
        let input_frame_count = unsafe { buffer.num_samples() };
        let (input_format, output_format) = Self::av_audio_formats(buffer);
        let converter = Self::av_audio_converter(&input_format, &output_format);
        let input_buffer = Self::input_buffer(input_frame_count, &input_format);
        let output_buffer = Self::output_buffer(&converter, &output_format);
        let output_format_description =
            Self::cm_audio_format_description(&output_format, &converter);
        let pts_counter = Cell::new(Self::pts_counter(buffer, &converter));

        FirstSampleInit {
            converter,
            input_buffer,
            input_frame_count,
            output_buffer,
            output_format_description,
            pts_counter,
        }
    }

    // (input_format, output_format)
    fn av_audio_formats(
        buffer: &CMSampleBuffer,
    ) -> (Retained<AVAudioFormat>, Retained<AVAudioFormat>) {
        let format_description = unsafe { buffer.format_description() }
            .expect("sample buffer should have a format description");
        let input_format = unsafe {
            // deprecated
            AVAudioFormat::initWithCMAudioFormatDescription(
                AVAudioFormat::alloc(),
                &format_description,
            )
        };

        let settings_copy = unsafe { input_format.settings() }.mutableCopy();
        settings_copy.insert(
            unsafe { AVFormatIDKey }.expect("AVFormatIDKey should be available"),
            &NSNumber::new_u32(kAudioFormatMPEG4AAC),
        );
        let output_format =
            unsafe { AVAudioFormat::initWithSettings(AVAudioFormat::alloc(), &settings_copy) }
                .expect("the modification made to the settings dict should be valid");

        (input_format, output_format)
    }

    fn av_audio_converter(
        input_format: &AVAudioFormat,
        output_format: &AVAudioFormat,
    ) -> Retained<AVAudioConverter> {
        unsafe {
            AVAudioConverter::initFromFormat_toFormat(
                AVAudioConverter::alloc(),
                input_format,
                output_format,
            )
        }
        .expect("AVAudioConverter should be able to perform the specified audio format conversion")
    }

    fn input_buffer(
        input_frame_count: isize,
        input_format: &AVAudioFormat,
    ) -> Retained<AVAudioPCMBuffer> {
        let buffer = unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                input_format,
                input_frame_count.try_into().unwrap(),
            )
        }
        .expect("AVAudioBuffer should be initialized successfully");
        unsafe { buffer.setFrameLength(input_frame_count as u32) };
        buffer
    }

    fn output_buffer(
        converter: &AVAudioConverter,
        output_format: &AVAudioFormat,
    ) -> Retained<AVAudioCompressedBuffer> {
        unsafe {
            AVAudioCompressedBuffer::initWithFormat_packetCapacity_maximumPacketSize(
                AVAudioCompressedBuffer::alloc(),
                output_format,
                // Every input sample buffer has 960 samples, while a standard AAC packet
                // holds 1024 samples. Therefore, each input into the encoder outputs either
                // 0 packets or 1 packet. A capacity of 1 packet for the buffer is enough.
                1,
                converter.maximumOutputPacketSize(),
            )
        }
    }

    fn cm_audio_format_description(
        av_output_format: &AVAudioFormat,
        converter: &AVAudioConverter,
    ) -> CFRetained<CMAudioFormatDescription> {
        let magic_cookie = unsafe { converter.magicCookie() }.unwrap();
        let magic_cookie_bytes = unsafe { magic_cookie.as_bytes_unchecked() };

        let mut stream_description = unsafe { av_output_format.streamDescription().read() }.clone();
        stream_description.mFramesPerPacket = 1024;
        let stream_description_ptr = NonNull::from_ref(&stream_description);

        let mut format_description_ptr = std::ptr::null();
        let status = unsafe {
            CMAudioFormatDescriptionCreate(
                None,
                stream_description_ptr,
                0,
                std::ptr::null(),
                magic_cookie_bytes.len(),
                magic_cookie_bytes.as_ptr().cast(),
                None,
                NonNull::from_mut(&mut format_description_ptr),
            )
        };
        assert_eq!(status, 0);
        unsafe { &*format_description_ptr }.retain()
    }

    fn pts_counter(buffer: &CMSampleBuffer, converter: &AVAudioConverter) -> i64 {
        let value = unsafe {
            buffer
                .presentation_time_stamp()
                .convert_scale(48000, CMTimeRoundingMethod::Default)
                .value
        };
        value - unsafe { converter.primeInfo() }.leadingFrames as i64
    }
}

pub(super) struct BufferQueue {
    // how long video should be kept for, in seconds
    duration: f64,
    // (pts, is_keyframe, buffer)
    buffers: VecDeque<(f64, bool, SendSampleBuffer)>,
}

impl BufferQueue {
    fn new(duration: f64) -> Self {
        Self {
            duration,
            buffers: VecDeque::new(),
        }
    }

    fn push(&mut self, buffer: SendSampleBuffer) {
        let CMTime {
            value, timescale, ..
        } = unsafe { buffer.presentation_time_stamp() };
        let latest_pts = value as f64 / timescale as f64;
        let is_keyframe = is_keyframe(&buffer);

        // drop all before (not including) the frame on this index
        // in other words, pop this many elements from thr front
        let mut drop_all_before = 0;
        for (i, (pts, is_keyframe, _)) in self.buffers.iter().enumerate() {
            if !is_keyframe {
                continue;
            }
            if (latest_pts - *pts) > self.duration {
                drop_all_before = i;
            }
        }
        self.buffers.drain(..drop_all_before);

        self.buffers.push_back((latest_pts, is_keyframe, buffer));
    }

    pub(super) fn get(&self) -> Option<RawRecording> {
        if self.buffers.is_empty() {
            return None;
        }
        let buffers: Vec<_> = self
            .buffers
            .iter()
            .map(|(_, _, buf)| buf.to_owned())
            .collect();
        Some(RawRecording { buffers })
    }
}

// Runs after `encoder_in` is dropped and the thread finishes.
// Finishes the compression session so it stops using the encoded frame sender,
// then drops the encoded frame sender.
impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // Invalid time will emit all pending frames from the session.
        unsafe { self.session.complete_frames(kCMTimeInvalid) };
        unsafe { self.session.invalidate() };
        // SAFETY: pointer is only freed here
        drop(unsafe { Arc::from_raw(self.queue_ptr) });
    }
}

// <https://developer.apple.com/documentation/coremedia/kcmsampleattachmentkey_notsync>
fn is_keyframe(buffer: &CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { buffer.sample_attachments_array(false) }) else {
        return false;
    };
    // SAFETY: All sample keys are CFStrings. <https://developer.apple.com/documentation/coremedia/sample-attachment-keys>
    let attachments = unsafe { attachments.cast_unchecked::<CFDictionary<CFString, CFType>>() };

    // The buffer is guaranteed to have one and only one sample
    // (from the check on the sender side of the channel)
    // which means that there should be one and only one attachment.
    let dict = attachments.get(0).unwrap();
    match dict.get(unsafe { kCMSampleAttachmentKey_NotSync }) {
        Some(not_keyframe) => {
            let not_keyframe = CFRetained::downcast::<CFBoolean>(not_keyframe)
                .expect("The key kCMSampleAttachmentKey_NotSync should be mapped to a CFBoolean")
                .value();
            !not_keyframe
        }
        // No NotSync -> yes keyframe
        None => true,
    }
}
