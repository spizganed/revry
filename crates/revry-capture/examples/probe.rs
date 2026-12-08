//! Starts capture for 5 seconds and prints diagnostics and the frame rate.
//!
//! Run: `cargo run -p revry-capture --example probe`

#[cfg(target_os = "linux")]
fn main() {
    use std::time::{Duration, Instant};

    use revry_capture::{CaptureConfig, CaptureSource, FrameData};

    let mut source = match CaptureSource::detect(CaptureConfig::default()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("probe: {e}");
            std::process::exit(1);
        }
    };
    println!("backend: {:?}", source.kind());
    let (tx, rx) = crossbeam_channel::bounded(8);
    if let Err(e) = source.start(tx) {
        eprintln!("probe: start failed: {e}");
        std::process::exit(1);
    }

    let start = Instant::now();
    let mut window = Instant::now();
    let (mut total, mut in_window, mut shm, mut dmabuf) = (0u64, 0u64, 0u64, 0u64);
    while start.elapsed() < Duration::from_secs(5) {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(frame) => {
                total += 1;
                in_window += 1;
                match frame.data {
                    FrameData::Shm { .. } => shm += 1,
                    FrameData::DmaBuf { .. } => dmabuf += 1,
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                eprintln!("probe: capture stopped");
                break;
            }
        }
        if window.elapsed() >= Duration::from_secs(1) {
            let fps = in_window as f64 / window.elapsed().as_secs_f64();
            println!("fps: {fps:.1}  {}", source.diagnostics().summary());
            window = Instant::now();
            in_window = 0;
        }
    }
    source.stop();
    let secs = start.elapsed().as_secs_f64();
    println!(
        "frames: {total} in {secs:.1} s ({:.1} fps), shm {shm}, dmabuf {dmabuf}",
        total as f64 / secs
    );
    println!("final: {}", source.diagnostics().summary());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("probe: only Linux capture exists");
}
