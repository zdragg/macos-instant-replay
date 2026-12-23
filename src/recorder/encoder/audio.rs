use std::{cell::Cell, ptr::NonNull, sync::Arc};

use block2::RcBlock;
use objc2::{AnyThread, rc::Retained};
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioCompressedBuffer, AVAudioConverter, AVAudioConverterInputStatus,
    AVAudioConverterOutputStatus, AVAudioFormat, AVAudioPCMBuffer, AVFormatIDKey,
};
use objc2_core_audio_types::kAudioFormatMPEG4AAC;
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescription, CMAudioFormatDescriptionCreate,
    CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer, CMSampleBuffer, CMTime,
    CMTimeFlags, CMTimeRoundingMethod,
};
use objc2_foundation::{NSError, NSMutableCopying, NSNumber};
use parking_lot::Mutex;
use snafu::OptionExt;

use crate::recorder::{
    encoder::{BufferQueue, CheckKeyframeError},
    shared::{self, MissingIdentifierError, SampleBufferKind, StatusError, SyncCMSampleBuffer},
};

#[derive(Debug, snafu::Snafu)]
pub(crate) enum AppendAudioBufferError {
    #[snafu(transparent)]
    Status { source: StatusError },

    #[snafu(transparent)]
    MissingIdentifier { source: MissingIdentifierError },

    #[snafu(transparent)]
    CheckKeyframe { source: CheckKeyframeError },

    #[snafu(display("AVAudioConverter failed to convert audio"))]
    ConvertAudioFailed { source: Retained<NSError> },

    #[snafu(display("output CMAudioFormatDescription is missing after creation"))]
    CreateOutputCMAudioFormatDescription,

    #[snafu(display("CMBlockBuffer is missing after creation"))]
    CreateCMBlockBuffer,

    #[snafu(display("CMAudioSampleBuffer is missing after creation"))]
    CreateCMAudioSampleBuffer,

    #[snafu(display("failed to initialize AVAudioConverter"))]
    InitAVAudioConverter,

    #[snafu(display("failed to initialize AVAudioPCMBuffer"))]
    InitAVAudioPCMBuffer,

    #[snafu(display("failed to get input CMFormatDescription from CMSampleBuffer"))]
    GetInputCMFormatDescription,

    #[snafu(display("failed to initialize AVAudioFormat"))]
    InitAVAudioFormat,

    #[snafu(display("failed to get magicCookie from AVAudioConverter"))]
    GetMagicCookie,
}

pub(crate) struct AudioEncoder {
    queue: Arc<Mutex<BufferQueue>>,
    state: Option<EncoderState>,
}

impl AudioEncoder {
    pub(crate) fn new(queue: Arc<Mutex<BufferQueue>>) -> Self {
        Self { queue, state: None }
    }

    pub(crate) fn append(&mut self, buffer: &CMSampleBuffer) -> Result<(), AppendAudioBufferError> {
        let EncoderState {
            converter,
            input_buffer,
            output_buffer,
            output_format_description,
            pts_counter,
        } = {
            match &mut self.state {
                Some(state) => state,
                None => self.state.insert(EncoderState::init(buffer)?),
            }
        };

        let input_frame_count = unsafe { buffer.num_samples() };
        unsafe { input_buffer.setFrameLength(input_frame_count as u32) };
        let status = unsafe {
            buffer.copy_pcm_data_into_audio_buffer_list(
                0,
                buffer.num_samples() as i32,
                input_buffer.mutableAudioBufferList(),
            )
        };
        StatusError::check("CMSampleBufferCopyPCMDataIntoAudioBufferList", status)?;
        let input_buffer_ptr: *mut AVAudioBuffer = Retained::as_ptr(input_buffer).cast_mut().cast();

        let maybe_ptr = Cell::new(Some(input_buffer_ptr));

        let input_block = RcBlock::new(
            move |_packet_count: u32,
                  out_status: NonNull<AVAudioConverterInputStatus>|
                  -> *mut AVAudioBuffer {
                match maybe_ptr.take() {
                    Some(ptr) => {
                        // SAFETY: destination is designed to be written to
                        unsafe { out_status.write(AVAudioConverterInputStatus::HaveData) };
                        ptr
                    }
                    None => {
                        // SAFETY: destination is designed to be written to
                        unsafe { out_status.write(AVAudioConverterInputStatus::NoDataNow) };
                        std::ptr::null_mut()
                    }
                }
            },
        );

        let mut error = None;
        let status = unsafe {
            converter.convertToBuffer_error_withInputFromBlock(
                output_buffer,
                Some(&mut error),
                RcBlock::as_ptr(&input_block),
            )
        };
        drop(input_block);

        match status {
            AVAudioConverterOutputStatus::HaveData => {
                // continue
            }
            AVAudioConverterOutputStatus::InputRanDry => {
                // The output buffer has capacity of 1, so if input
                // couldn't fulfill the request, there is nothing in
                // the output buffer.
                return Ok(());
            }
            AVAudioConverterOutputStatus::Error => {
                return Err(AppendAudioBufferError::ConvertAudioFailed {
                    source: error.unwrap_or_else(shared::missing_error),
                });
            }
            _ => {}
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
        StatusError::check("CMBlockBufferCreateWithMemoryBlock", status)?;
        let block_buffer = unsafe {
            CFRetained::from_raw(NonNull::new(block_buffer_ptr).context(CreateCMBlockBufferSnafu)?)
        };

        let status = unsafe {
            CMBlockBuffer::replace_data_bytes(output_buffer.data(), &block_buffer, 0, byte_length)
        };
        StatusError::check("CMBlockBufferReplaceDataBytes", status)?;

        let next = CMTime {
            value: *pts_counter,
            timescale: shared::AUDIO_SAMPLE_RATE as i32,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        };
        *pts_counter += 1024;

        let mut sample_buffer_ptr = std::ptr::null_mut();
        let status = unsafe {
            CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                &block_buffer,
                output_format_description,
                output_buffer.packetCount() as isize,
                next,
                output_buffer.packetDescriptions(),
                NonNull::from_mut(&mut sample_buffer_ptr),
            )
        };
        StatusError::check(
            "CMAudioSampleBufferCreateReadyWithPacketDescriptions",
            status,
        )?;
        let sample_buffer = unsafe {
            CFRetained::from_raw(
                NonNull::new(sample_buffer_ptr).context(CreateCMAudioSampleBufferSnafu)?,
            )
        };

        self.queue.lock().push(SyncCMSampleBuffer::new(
            sample_buffer,
            SampleBufferKind::Audio,
        ))?;

        Ok(())
    }
}

struct EncoderState {
    converter: Retained<AVAudioConverter>,
    input_buffer: Retained<AVAudioPCMBuffer>,
    output_buffer: Retained<AVAudioCompressedBuffer>,
    output_format_description: CFRetained<CMAudioFormatDescription>,
    pts_counter: i64,
}

impl EncoderState {
    fn init(buffer: &CMSampleBuffer) -> Result<EncoderState, AppendAudioBufferError> {
        let (input_format, output_format) = Self::av_audio_formats(buffer)?;

        let converter = unsafe {
            AVAudioConverter::initFromFormat_toFormat(
                AVAudioConverter::alloc(),
                &input_format,
                &output_format,
            )
        }
        .context(InitAVAudioConverterSnafu)?;

        let input_frame_count = unsafe { buffer.num_samples() };
        let input_buffer = unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                &input_format,
                input_frame_count as u32,
            )
        }
        .context(InitAVAudioPCMBufferSnafu)?;

        let output_buffer = unsafe {
            AVAudioCompressedBuffer::initWithFormat_packetCapacity_maximumPacketSize(
                AVAudioCompressedBuffer::alloc(),
                &output_format,
                // Every input sample buffer has 960 samples, while a standard AAC packet
                // holds 1024 samples. Therefore, each input into the encoder outputs either
                // 0 packets or 1 packet. A capacity of 1 packet for the buffer is enough.
                1,
                converter.maximumOutputPacketSize(),
            )
        };
        let output_format_description =
            Self::output_format_description(&output_format, &converter)?;
        let pts_counter = Self::pts_counter(buffer, &converter);

        Ok(EncoderState {
            converter,
            input_buffer,
            output_buffer,
            output_format_description,
            pts_counter,
        })
    }

    // (input_format, output_format)
    fn av_audio_formats(
        buffer: &CMSampleBuffer,
    ) -> Result<(Retained<AVAudioFormat>, Retained<AVAudioFormat>), AppendAudioBufferError> {
        let input_format_description =
            unsafe { buffer.format_description() }.context(GetInputCMFormatDescriptionSnafu)?;
        let input_format = unsafe {
            // deprecated
            AVAudioFormat::initWithCMAudioFormatDescription(
                AVAudioFormat::alloc(),
                &input_format_description,
            )
        };

        let settings_copy = unsafe { input_format.settings() }.mutableCopy();
        settings_copy.insert(
            unsafe { shared::get_identifier!(AVFormatIDKey) }?,
            &NSNumber::new_u32(kAudioFormatMPEG4AAC),
        );
        let output_format =
            unsafe { AVAudioFormat::initWithSettings(AVAudioFormat::alloc(), &settings_copy) }
                .context(InitAVAudioFormatSnafu)?;

        Ok((input_format, output_format))
    }

    fn output_format_description(
        av_output_format: &AVAudioFormat,
        converter: &AVAudioConverter,
    ) -> Result<CFRetained<CMAudioFormatDescription>, AppendAudioBufferError> {
        let magic_cookie = unsafe { converter.magicCookie() }.context(GetMagicCookieSnafu)?;
        let magic_cookie_bytes = unsafe { magic_cookie.as_bytes_unchecked() };

        let mut stream_description = unsafe { av_output_format.streamDescription().read() };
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
        StatusError::check("CMAudioFormatDescriptionCreate", status)?;

        Ok(unsafe {
            CFRetained::from_raw(
                NonNull::new(format_description_ptr.cast_mut())
                    .context(CreateOutputCMAudioFormatDescriptionSnafu)?,
            )
        })
    }

    fn pts_counter(buffer: &CMSampleBuffer, converter: &AVAudioConverter) -> i64 {
        let value = unsafe {
            buffer
                .presentation_time_stamp()
                .convert_scale(
                    shared::AUDIO_SAMPLE_RATE as i32,
                    CMTimeRoundingMethod::Default,
                )
                .value
        };
        value - unsafe { converter.primeInfo() }.leadingFrames as i64
    }
}
