use std::{
    fs::File,
    io::{BufWriter, Write},
    ops::Deref,
    path::Path,
    thread,
    time::Duration,
};

fn main() {
    let filter = macos_instant_replay::pick().expect("user shouldn't cancel prompt");
    let recorder = filter.start_recording(2.5f64);
    thread::sleep(Duration::from_millis(2500));
    let raw = recorder.get().unwrap();
    write_to("output1.mp4", raw.mux());

    thread::sleep(Duration::from_millis(2500));
    let raw = recorder.get().unwrap();
    write_to("output2.mp4", raw.mux());

    thread::sleep(Duration::from_millis(2500));
    let raw = recorder.get().unwrap();
    write_to("output3.mp4", raw.mux());
}

fn write_to(path: impl AsRef<Path>, bytes: Vec<impl Deref<Target = [u8]>>) {
    let file = File::create(path.as_ref()).unwrap();
    let mut buf_writer = BufWriter::new(file);

    for byte_segment in bytes {
        buf_writer.write_all(&byte_segment).unwrap()
    }
}
