use std::{
    cell::OnceCell,
    sync::mpsc::{Receiver, Sender},
};

use objc2::{AnyThread, rc::Retained};
use objc2_avf_audio::{AVAudioConverter, AVAudioFormat, AVFormatIDKey};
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

struct FirstSampleInit {
    converter: Retained<AVAudioConverter>,
}

impl AudioEncoder {
    fn new(to_writer: Sender<EncodedCMSampleBuffer>) -> Self {
        Self {
            to_writer,
            first_sample_init: OnceCell::new(),
        }
    }

    fn encode(&self, buffer: &CMSampleBuffer) {
        let FirstSampleInit { converter } = self
            .first_sample_init
            .get_or_init(|| self.first_sample_init(buffer));

        // TODO: encode
    }

    fn first_sample_init(&self, buffer: &CMSampleBuffer) -> FirstSampleInit {
        let format_description = unsafe { buffer.format_description() }
            .expect("sample buffer should have a format description");
        let from_format = unsafe {
            // deprecated
            AVAudioFormat::initWithCMAudioFormatDescription(
                AVAudioFormat::alloc(),
                &format_description,
            )
        };

        let settings_copy = unsafe { from_format.settings() }.mutableCopy();
        settings_copy.insert(
            unsafe { AVFormatIDKey }.expect("AVFormatIDKey should be available"),
            &NSNumber::new_u32(kAudioFormatMPEG4AAC),
        );
        let to_format =
            unsafe { AVAudioFormat::initWithSettings(AVAudioFormat::alloc(), &settings_copy) }
                .expect("the modification made to the settings dict should be valid");

        let converter = unsafe {
            AVAudioConverter::initFromFormat_toFormat(
                AVAudioConverter::alloc(),
                &from_format,
                &to_format,
            )
        }
        .expect("AVAudioConverter should be able to perform the specified audio format conversion");
        println!(
            "converter successfully created, debug info: {:?}",
            converter
        );

        FirstSampleInit { converter }
    }
}
