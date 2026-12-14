use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    thread,
    time::Duration,
};

use macos_instant_replay::{ContentFilter, RawRecording, RecorderError};

fn main() {
    // shows the system picker, returns None if the user cancels
    let filter = ContentFilter::pick().expect("user shouldn't cancel prompt");

    // keeps the last 3 seconds of video and audio
    let recorder = filter.start_recording(3.0);

    for i in 0..5 {
        thread::sleep(Duration::from_secs(2));
        // returns the last 3 seconds as a unmuxed raw HEVC MPEG-4 video frames
        write_to(format!("output{}.mp4", i), recorder.get());
    }
}

fn write_to(path: impl AsRef<Path>, recording: Result<RawRecording, RecorderError>) {
    // explicitly handle error
    let recording = match recording {
        Ok(recording) => recording,
        Err(e) => {
            println!("recorder broke: {}", e.reason());
            // the last 3 seconds of video still available after error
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
