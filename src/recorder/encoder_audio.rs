use std::{
    cell::{Cell, OnceCell},
    ptr::NonNull,
    sync::mpsc::{Receiver, Sender},
};

use block2::RcBlock;
use objc2::{AnyThread, rc::Retained};
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioCompressedBuffer, AVAudioConverter, AVAudioConverterInputStatus,
    AVAudioConverterOutputStatus, AVAudioFormat, AVAudioPCMBuffer, AVFormatIDKey,
};
use objc2_core_audio_types::kAudioFormatMPEG4AAC;
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSMutableCopying, NSNumber};

use crate::recorder::{AudioEncoderCommand, EncodedCMSampleBuffer};

pub(super) fn spawn(
    from_stream: Receiver<AudioEncoderCommand>,
    to_writer: Sender<EncodedCMSampleBuffer>,
) {
    std::thread::spawn(move || {
        let encoder = AudioEncoder::new(to_writer);
        while let Ok(command) = from_stream.recv() {
            match command {
                AudioEncoderCommand::Encode(buffer) => {
                    encoder.encode(&buffer);
                }
            }
        }
    });
}

struct AudioEncoder {
    to_writer: Sender<EncodedCMSampleBuffer>,
    first_sample_init: OnceCell<FirstSampleInit>,
}

impl AudioEncoder {
    fn new(to_writer: Sender<EncodedCMSampleBuffer>) -> Self {
        Self {
            to_writer,
            first_sample_init: OnceCell::new(),
        }
    }

    fn encode(&self, buffer: &CMSampleBuffer) {
        println!("audio sample count: {}", unsafe { buffer.num_samples() });
        let FirstSampleInit {
            converter,
            input_buffer,
            input_frame_count,
            output_buffer,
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
            AVAudioConverterOutputStatus::HaveData => {}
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
    }
}

struct FirstSampleInit {
    converter: Retained<AVAudioConverter>,
    input_buffer: Retained<AVAudioPCMBuffer>,
    input_frame_count: isize,
    output_buffer: Retained<AVAudioCompressedBuffer>,
}

impl FirstSampleInit {
    fn init(buffer: &CMSampleBuffer) -> FirstSampleInit {
        let input_frame_count = unsafe { buffer.num_samples() };
        let (input_format, output_format) = Self::formats(buffer);
        let converter = Self::converter(&input_format, &output_format);
        let input_buffer = Self::input_buffer(input_frame_count, &input_format);
        let output_buffer = Self::output_buffer(&converter, &output_format);

        FirstSampleInit {
            converter,
            input_buffer,
            input_frame_count,
            output_buffer,
        }
    }

    // (input_format, output_format)
    fn formats(buffer: &CMSampleBuffer) -> (Retained<AVAudioFormat>, Retained<AVAudioFormat>) {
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

    fn converter(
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
        unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                input_format,
                input_frame_count.try_into().unwrap(),
            )
        }
        .expect("AVAudioBuffer should be initialized successfully")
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
}
