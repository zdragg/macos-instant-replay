//! A small recorder CLI.
//!
//! Enter r to save the last 30 seconds to `clip{i}.mp4`.
//! Enter q to quit.
//!
//! Has error handling.

use std::{
    fs::File,
    io::{BufWriter, Write},
    num::NonZeroU16,
    sync::Arc,
};

use macos_instant_replay::{
    config::{Channels, Codec, ContentFilter, NonZeroDuration, PickerTargets, RecorderConfig},
    error::{PickContentErrorKind, RecordingError, RecordingErrorKind},
};

enum Event {
    RecorderError(Arc<RecordingError>),
    GetRecording,
    PrintDebug,
    Quit,
}

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    // shows the system picker
    let filter = match ContentFilter::pick(PickerTargets::default()) {
        Ok(filter) => filter,
        Err(err) => match err.kind() {
            PickContentErrorKind::UserCancelled => {
                println!("user cancelled selection, exiting");
                return Ok(());
            }
            _ => return Err(err.into()),
        },
    };

    let config = RecorderConfig::builder()
        // REQUIRED
        .filter(filter)
        .buffer_duration(NonZeroDuration::from_secs::<10>()) // keeps the last 30 seconds
        // OPTIONAL
        .width(1920) // output resolution, content is stretched to fit
        .height(1080) // if unset, uses original resolution
        .maximum_frame_rate(NonZeroU16::new(60).unwrap())
        .shows_cursor(true)
        .captures_audio(true)
        .audio_channels(Channels::Stereo) // Stereo, Mono
        .excludes_current_process_audio(true) // leave this app's own sounds out of recording
        .codec(Codec::Hevc) // H264, HEVC
        .max_keyframe_interval(NonZeroDuration::from_secs::<1>()) // maximum seconds between keyframes
        .average_bit_rate(8_000_000) // target bit rate that the encoder tries to achieve in the long term
        .build();

    let (event_tx, event_rx) = std::sync::mpsc::channel();

    let recorder = config.start_recording_with({
        let event_tx = event_tx.clone();
        move |error| {
            let _ = event_tx.send(Event::RecorderError(error));
        }
    })?;

    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            if let Ok(line) = line {
                match line.as_str() {
                    "r" => {
                        let _ = event_tx.send(Event::GetRecording);
                    }
                    "q" => {
                        break;
                    }
                    "d" => {
                        let _ = event_tx.send(Event::PrintDebug);
                    }
                    _ => {}
                }
            }
        }
        let _ = event_tx.send(Event::Quit);
    });

    let mut output_count = 0;
    while let Ok(event) = event_rx.recv() {
        match event {
            Event::GetRecording => {
                // explicitly handle error
                let maybe_unmuxed = match recorder.get() {
                    Ok(recording) => recording,
                    Err(e) => {
                        eprintln!("recorder broke: {}", snafu::Report::from_error(&e));
                        // the buffered video is still available after an error
                        e.into_unmuxed()
                    }
                };

                let Some(unmuxed) = maybe_unmuxed else {
                    println!("tried to get recording but nothing was captured");
                    continue;
                };
                // mux the raw frames into fragmented HEVC MPEG-4 video
                let muxed = unmuxed.mux()?;

                let file = File::create(format!("clip{output_count}.mp4"))?;
                output_count += 1;
                let mut buf_writer = BufWriter::new(file);
                for byte_segment in muxed.get() {
                    buf_writer.write_all(byte_segment)?
                }
            }
            Event::RecorderError(e) => {
                let filename = match e.kind() {
                    RecordingErrorKind::UserStopped => {
                        println!("user stopped the stream, saving clip and exiting");
                        "clip_before_stop.mp4"
                    }
                    RecordingErrorKind::NoCaptureSource => {
                        eprintln!("capture source can no longer be found, may be caused by");
                        eprintln!("display disconnect or selected window being closed");
                        "clip_before_disappear.mp4"
                    }
                    _ => {
                        eprintln!("recorder broke, error chain:");
                        eprintln!("{:?}", color_eyre::Report::new(e));
                        "clip_before_error.mp4"
                    }
                };

                // all subsequent recorder.get() will be errors
                let maybe_unmuxed = recorder.get().unwrap_err().into_unmuxed();
                let Some(unmuxed) = maybe_unmuxed else {
                    println!("tried to get recording but nothing was captured");
                    break;
                };

                let muxed = unmuxed.mux()?;

                let file = File::create(filename)?;
                let mut buf_writer = BufWriter::new(file);
                for byte_segment in muxed.get() {
                    buf_writer.write_all(byte_segment)?
                }
                break;
            }
            Event::PrintDebug => println!("{:#?}", recorder),
            Event::Quit => break,
        }
    }

    Ok(())
}
