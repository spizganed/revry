//! Shrink tests with libx264, libopus and ffprobe.

mod common;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use common::*;
use revry_encode::{
    AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder, BackendPreference, Container,
    PixelFormat, Plane, ReplayBuffer, ShrinkError, ShrinkOptions, ShrinkTarget, StreamParams,
    VideoFrame, save_mkv, shrink,
};

const SECONDS: u32 = 6;

/// Like `record`, with noise on top of the gradient so that the clip is
/// big at the dev profile quality.
fn record_noisy(seconds: u32, buffer_seconds: u32) -> (ReplayBuffer, StreamParams) {
    let mut enc = open_encoder(buffer_seconds);
    let buf = ReplayBuffer::new(buffer_seconds, 0);
    let frame_ns = 1_000_000_000 / i64::from(FPS);
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    for i in 0..seconds * FPS {
        let (mut y, uv) = nv12_frame(i);
        for px in y.iter_mut() {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            *px = px.wrapping_add((rng & 0x1f) as u8);
        }
        let f = VideoFrame {
            width: WIDTH,
            height: HEIGHT,
            format: PixelFormat::Nv12,
            pts_ns: i64::from(i) * frame_ns,
            planes: vec![
                Plane {
                    data: &y,
                    stride: WIDTH as usize,
                },
                Plane {
                    data: &uv,
                    stride: WIDTH as usize,
                },
            ],
        };
        for p in enc.encode(&f).expect("encode") {
            buf.push(p);
        }
    }
    for p in enc.finish().expect("flush") {
        buf.push(p);
    }
    (buf, enc.stream_params().clone())
}

/// 6 s of 720p video with two Opus tracks, as MKV.
fn make_source(path: &Path) {
    let (buf, vparams) = record_noisy(SECONDS, 10);
    let mut streams = vec![vparams];
    for (i, title) in ["Game", "Mic"].iter().enumerate() {
        let mut enc = AudioEncoder::open(128_000, i + 1, title).expect("libopus");
        let block_ns = 1_000_000_000 * AUDIO_FRAME as i64 / i64::from(AUDIO_RATE);
        for n in 0..(i64::from(SECONDS) * 1_000_000_000 / block_ns) {
            let mut s = Vec::with_capacity(AUDIO_FRAME * AUDIO_CHANNELS);
            for k in 0..AUDIO_FRAME {
                let t = (n as usize * AUDIO_FRAME + k) as f32 / AUDIO_RATE as f32;
                let v = (t * 440.0 * (i as f32 + 1.0) * std::f32::consts::TAU).sin() * 0.3;
                s.extend([v, v]);
            }
            for p in enc.encode(n * block_ns, &s).expect("encode") {
                buf.push(p);
            }
        }
        for p in enc.finish().expect("flush") {
            buf.push(p);
        }
        streams.push(enc.stream_params().clone());
    }
    save_mkv(&buf.snapshot(), &streams, path).expect("save source");
}

fn options(target: ShrinkTarget) -> ShrinkOptions {
    let mut o = ShrinkOptions::new(dev_profile(10), target);
    o.backend = BackendPreference::Software;
    o
}

/// Titles of the audio streams. MP4 keeps a title only as the handler name.
fn audio_titles(path: &Path) -> Vec<Option<String>> {
    let ictx = ffmpeg_next::format::input(path).unwrap();
    ictx.streams()
        .skip(1)
        .map(|s| revry_encode::stream_title(&s.metadata()))
        .collect()
}

#[test]
fn shrink_to_one_mb() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let src_size = std::fs::metadata(&src).unwrap().len();
    assert!(src_size > 2_000_000, "source is only {src_size} bytes");

    let out = dir.path().join("out.mp4");
    let mut seen = Vec::new();
    let report = shrink(
        &src,
        &out,
        &options(ShrinkTarget::SizeMb(1.0)),
        &mut |p| seen.push(p),
        &AtomicBool::new(false),
    )
    .expect("shrink");

    let size = std::fs::metadata(&out).unwrap().len();
    assert!(size <= 1_000_000, "output {size} bytes");
    assert!(size >= 600_000, "output {size} bytes");
    assert_eq!(report.output_bytes, size);
    assert!(report.two_pass);
    assert_eq!(report.encoder, "libx264");
    assert_eq!(report.plan.unwrap().audio_kbps, 96);

    let (dur, codecs) = probe(&out);
    assert!((dur - f64::from(SECONDS)).abs() <= 0.2, "duration {dur}");
    assert_eq!(codecs, ["h264", "opus"]);
    assert_eq!(audio_titles(&out), [Some("Mix".into())]);

    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "not monotonic");
    assert_eq!(seen.last(), Some(&1.0));
    assert!(seen.len() > 10);
}

#[test]
fn shrink_crf_to_mkv_and_small_target_mix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let mut o = options(ShrinkTarget::Crf(32));
    o.container = Container::Mkv;
    let r = shrink(&src, &out, &o, &mut |_| {}, &AtomicBool::new(false)).expect("shrink");
    assert!(!r.two_pass);
    assert!(r.plan.is_none());
    let (dur, codecs) = probe(&out);
    assert!((dur - f64::from(SECONDS)).abs() <= 0.2, "duration {dur}");
    assert_eq!(codecs, ["h264", "opus"]);
    assert_eq!(audio_titles(&out), [Some("Mix".into())]);

    // A small target lowers the mix to 48 kbit/s (96 kbit/s is more than a
    // quarter of the budget).
    let out = dir.path().join("small.mp4");
    let r = shrink(
        &src,
        &out,
        &options(ShrinkTarget::SizeMb(0.25)),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .expect("shrink");
    assert_eq!(r.plan.unwrap().audio_kbps, 48);
    let size = std::fs::metadata(&out).unwrap().len();
    assert!(size <= 250_000, "output {size} bytes");
    let (dur, codecs) = probe(&out);
    assert!((dur - f64::from(SECONDS)).abs() <= 0.2, "duration {dur}");
    assert_eq!(codecs, ["h264", "opus"]);
    assert_eq!(audio_titles(&out), [Some("Mix".into())]);
}

#[test]
fn impossible_target_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    let r = shrink(
        &src,
        &out,
        &options(ShrinkTarget::SizeMb(0.02)),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert!(
        matches!(r, Err(ShrinkError::TargetTooSmall { .. })),
        "{r:?}"
    );
    assert!(!out.exists());
    let r = shrink(
        &src,
        &out,
        &options(ShrinkTarget::Crf(99)),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert!(matches!(r, Err(ShrinkError::BadTarget(_))));
}

#[test]
fn cancel_stops_and_removes_output() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    let r = shrink(
        &src,
        &out,
        &options(ShrinkTarget::SizeMb(1.0)),
        &mut |_| {},
        &AtomicBool::new(true),
    );
    assert!(matches!(r, Err(ShrinkError::Cancelled)), "{r:?}");
    assert!(!out.exists());
}

#[test]
fn failed_job_keeps_an_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    std::fs::write(&out, b"user file").unwrap();
    for target in [
        ShrinkTarget::SizeMb(0.02),
        ShrinkTarget::Crf(99),
        ShrinkTarget::SizeMb(-1.0),
    ] {
        let r = shrink(
            &src,
            &out,
            &options(target),
            &mut |_| {},
            &AtomicBool::new(false),
        );
        assert!(r.is_err());
    }
    let r = shrink(
        &src,
        &out,
        &options(ShrinkTarget::SizeMb(1.0)),
        &mut |_| {},
        &AtomicBool::new(true),
    );
    assert!(matches!(r, Err(ShrinkError::Cancelled)), "{r:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"user file");
    // No temporary file stays in the folder.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

#[test]
fn success_replaces_an_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    std::fs::write(&out, b"old").unwrap();
    let report = shrink(
        &src,
        &out,
        &options(ShrinkTarget::SizeMb(1.0)),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(std::fs::metadata(&out).unwrap().len(), report.output_bytes);
    assert!(report.output_bytes > 1000);
}

/// A padded AV1 clip (1920x1088 coded, crop 8) shrinks to 1920x1080, and the
/// output has no crop data.
#[test]
fn shrink_applies_the_container_crop() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    let (buf, params) = av1_padded_clip(1920, 1088, 8);
    save_mkv(&buf.snapshot(), std::slice::from_ref(&params), &src).unwrap();
    assert_eq!(probe_video_size(&src), (1920, 1088, 8));

    let out = dir.path().join("out.mp4");
    shrink(
        &src,
        &out,
        &options(ShrinkTarget::Crf(30)),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .expect("shrink");
    assert_eq!(probe_video_size(&out), (1920, 1080, 0));
}

/// AMD and Intel run VA-API in `Auto`. Shrink cannot, so it must say so
/// before it makes a file.
#[test]
fn shrink_without_a_usable_encoder_fails_early() {
    let mut profile = dev_profile(10);
    profile.architecture.vendor = revry_core::Vendor::Amd;
    assert!(!revry_encode::has_encoder(
        &profile,
        BackendPreference::Auto
    ));
    assert!(revry_encode::has_encoder(
        &profile,
        BackendPreference::Software
    ));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.mp4");
    let r = shrink(
        &dir.path().join("missing.mkv"),
        &out,
        &ShrinkOptions::new(profile, ShrinkTarget::Crf(30)),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert!(matches!(
        r,
        Err(ShrinkError::Encode(revry_encode::EncodeError::NoEncoder(_)))
    ));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// A profile with HEVC still gives H.264: the file must play in Discord.
#[test]
fn shrink_writes_h264_for_an_hevc_profile() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    let mut o = options(ShrinkTarget::Crf(32));
    o.profile.recommended.codec = "hevc".into();
    let r = shrink(&src, &out, &o, &mut |_| {}, &AtomicBool::new(false)).expect("shrink");
    assert_eq!(r.encoder, "libx264");
    let (_, codecs) = probe(&out);
    assert_eq!(codecs, ["h264", "opus"]);
}
