//! Starts capture for 5 seconds and prints diagnostics and the frame rate.
//!
//! DMA-BUF frames go through the GPU importer of the first vendor that
//! opens (NVIDIA, AMD, Intel), like the daemon does.
//!
//! Run: `cargo run -p revry-capture --example probe`

#[cfg(target_os = "linux")]
fn main() {
    use std::time::{Duration, Instant};

    use revry_capture::{CaptureConfig, CaptureSource, DmaBufFormats, FrameData};
    use revry_core::Vendor;
    use revry_encode::Importer;
    use revry_encode::gpu::{DmaBuf, DmaBufPlane};
    use std::os::fd::AsFd;

    let mut importer = [Vendor::Nvidia, Vendor::Amd, Vendor::Intel]
        .into_iter()
        .find_map(|v| match Importer::open(v) {
            Ok(i) => Some(i),
            Err(e) => {
                println!("importer {v:?}: {e}");
                None
            }
        });
    println!("importer: {importer:?}");

    let mut source = match CaptureSource::detect(CaptureConfig::default()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("probe: {e}");
            std::process::exit(1);
        }
    };
    println!("backend: {:?}", source.kind());
    if let Some(i) = &importer {
        let formats = DmaBufFormats::query(|f| i.modifiers(f));
        println!("dmabuf formats: {formats:?}");
        source.set_dmabuf_formats(formats);
    }
    let (tx, rx) = crossbeam_channel::bounded(8);
    if let Err(e) = source.start(tx, &revry_capture::Cancel::default()) {
        eprintln!("probe: start failed: {e}");
        std::process::exit(1);
    }

    let start = Instant::now();
    let mut window = Instant::now();
    let (mut total, mut in_window, mut shm, mut dmabuf) = (0u64, 0u64, 0u64, 0u64);
    let (mut imported, mut import_ms) = (0u64, 0.0f64);
    while start.elapsed() < Duration::from_secs(5) {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(frame) => {
                total += 1;
                in_window += 1;
                match &frame.data {
                    FrameData::Shm { .. } => shm += 1,
                    FrameData::DmaBuf {
                        fds,
                        offsets,
                        strides,
                        modifier,
                        ..
                    } => {
                        dmabuf += 1;
                        let planes = fds
                            .iter()
                            .zip(offsets)
                            .zip(strides)
                            .map(|((fd, &offset), &pitch)| DmaBufPlane {
                                fd: fd.as_fd(),
                                offset,
                                pitch,
                            })
                            .collect();
                        let buf = DmaBuf {
                            width: frame.width,
                            height: frame.height,
                            fourcc: frame.format,
                            modifier: *modifier,
                            planes,
                        };
                        let t = Instant::now();
                        match importer.as_mut().map(|i| i.import(&buf, 0)) {
                            Some(Ok(_)) => {
                                imported += 1;
                                import_ms += t.elapsed().as_secs_f64() * 1000.0;
                            }
                            Some(Err(e)) => {
                                println!("import failed (modifier {modifier:#x}): {e}");
                                source.report_dmabuf_failure(Some(*modifier));
                            }
                            None => source.report_dmabuf_failure(None),
                        }
                    }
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
    if imported > 0 {
        println!(
            "imported {imported} DMA-BUF frames, {:.2} ms each",
            import_ms / imported as f64
        );
    }
    println!("final: {}", source.diagnostics().summary());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("probe: only Linux capture exists");
}
