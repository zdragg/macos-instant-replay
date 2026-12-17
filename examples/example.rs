use std::{
    fs::File,
    io::{BufWriter, Write},
    num::NonZeroU16,
    path::Path,
    thread,
    time::Duration,
};

use macos_instant_replay::{
    Channels, Codec, ContentFilter, RawRecording, RecorderConfig, RecorderError,
};

fn main() {
    if !macos_instant_replay::is_supported() {
        panic!("requires macOS 14+")
    }

    // shows the system picker, returns None if the user cancels
    let filter = ContentFilter::pick().expect("user shouldn't cancel prompt");

    let config = RecorderConfig::builder()
        // REQUIRED
        .filter(filter)
        .buffer_duration(30.0) // keeps the last 30 seconds
        // OPTIONAL
        .width(1920) // output resolution, content is stretched to fit
        .height(1080) // if unset, uses original resolution
        .maximum_frame_rate(60) // max fps, 0 = display native refresh rate
        .shows_cursor(true)
        .captures_audio(true)
        .audio_channels(Channels::Stereo)
        .excludes_current_process_audio(true) // leave this app's own sounds out of recording
        .codec(Codec::Hevc)
        .max_keyframe_interval(NonZeroU16::MIN) // maximum seconds between keyframes
        .average_bit_rate(8_000_000) // target bit rate that the encoder tries to achieve in the long term
        .build();
    let recorder = config.start_recording();

    for i in 0..3 {
        thread::sleep(Duration::from_secs(2));
        // returns up to the last 30 seconds unmuxed
        write_to(format!("output{i}.mp4"), recorder.get());
    }
}

fn write_to(path: impl AsRef<Path>, recording: Result<RawRecording, RecorderError>) {
    // explicitly handle error
    let recording = match recording {
        Ok(recording) => recording,
        Err(e) => {
            println!("recorder broke: {}", e.reason());
            // the buffered video is still available after an error
            e.into_inner()
        }
    };

    // mux the raw frames into fragmented HEVC MPEG-4 video
    let bytes = recording.mux().unwrap();

    let file = File::create(path.as_ref()).unwrap();
    let mut buf_writer = BufWriter::new(file);

    for byte_segment in bytes {
        buf_writer.write_all(&byte_segment).unwrap()
    }
}
