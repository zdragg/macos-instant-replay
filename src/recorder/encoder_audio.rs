use std::sync::mpsc::{Receiver, Sender};

use objc2_core_media::CMSampleBuffer;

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
}

impl AudioEncoder {
    fn new(to_writer: Sender<EncodedCMSampleBuffer>) -> Self {
        Self { to_writer }
    }

    fn encode(&self, buffer: &CMSampleBuffer) {}
}
