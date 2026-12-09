use std::{
    fs::File,
    io::{BufWriter, Write},
    ops::Deref,
    path::Path,
    thread,
    time::Duration,
};

use rem_capture::Recorder;

fn main() {
    let recorder = Recorder::start(100).expect("user shouldn't cancel prompt");
    thread::sleep(Duration::from_secs(3));
    let bytes = recorder.get();
    write_to("output1.mp4", bytes);

    thread::sleep(Duration::from_secs(3));
    let bytes = recorder.get();
    write_to("output2.mp4", bytes);

    thread::sleep(Duration::from_secs(3));
    let bytes = recorder.get();
    write_to("output3.mp4", bytes);
}

fn write_to(path: impl AsRef<Path>, bytes: impl Iterator<Item = impl Deref<Target = [u8]>>) {
    let file = File::create(path.as_ref()).unwrap();
    let mut buf_writer = BufWriter::new(file);

    for byte_segment in bytes {
        buf_writer.write_all(&byte_segment).unwrap()
    }
}
