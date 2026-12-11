//! `frame FILE [SECS]`: a frame of FILE through the range server, as
//! vork-extractd takes one; with `VORK_EXTRACT_DEBUG=1`, ffmpeg's errors.
fn main() {
    let path = std::env::args().nth(1).expect("frame FILE [SECS]");
    let secs = std::env::args().nth(2).and_then(|s| s.parse().ok());
    let mut f = std::fs::File::open(&path).unwrap();
    let size = f.metadata().unwrap().len();
    let t = std::time::Instant::now();
    match vork_extract::video_frame_from(&mut f, size, secs) {
        Some(j) => println!("{} bytes of JPEG in {:?}", j.len(), t.elapsed()),
        None => println!("no frame ({:?})", t.elapsed()),
    }
}
