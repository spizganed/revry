//! Shared helpers: synthetic frames and a software-encoded replay buffer.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;

use revry_core::GpuProfile;
use revry_encode::{
    BackendPreference, Encoder, PixelFormat, Plane, ReplayBuffer, StreamParams, VideoFrame,
    candidates,
};

pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 720;
pub const FPS: u32 = 30;

/// H.264, constant QP, 2 B-frames, 1 s GOP.
pub fn dev_profile(buffer_seconds: u32) -> GpuProfile {
    GpuProfile::from_toml(&format!(
        r#"
        [architecture]
        vendor = "nvidia"
        generation = "dev"
        [recommended]
        codec = "h264"
        rate_control = "cqp"
        cqp_value = 30
        b_frames = 2
        keyframe_interval_sec = 1
        max_resolution = "720p"
        fps = {FPS}
        buffer_seconds = {buffer_seconds}
        buffer_storage = "ram"
        "#
    ))
    .expect("profile")
}

/// Open libx264 for the dev profile.
pub fn open_encoder(buffer_seconds: u32) -> Encoder {
    let c = candidates(
        &dev_profile(buffer_seconds),
        u32::MAX,
        BackendPreference::Software,
    )
    .expect("candidates");
    Encoder::open(&c, WIDTH, HEIGHT, FPS).expect("libx264 opens")
}

/// NV12 frame `i`: a moving gradient.
pub fn nv12_frame(i: u32) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let mut y = vec![0u8; w * h];
    for (r, row) in y.chunks_mut(w).enumerate() {
        for (c, px) in row.iter_mut().enumerate() {
            *px = ((c + r + i as usize * 4) & 0xff) as u8;
        }
    }
    let uv = vec![(128 + (i % 64)) as u8; w * h / 2];
    (y, uv)
}

/// Encode `seconds` of synthetic frames into a buffer of `buffer_seconds`.
pub fn record(seconds: u32, buffer_seconds: u32) -> (ReplayBuffer, StreamParams) {
    let mut enc = open_encoder(buffer_seconds);
    let buf = ReplayBuffer::new(buffer_seconds, 0);
    let frame_ns = 1_000_000_000 / i64::from(FPS);
    for i in 0..seconds * FPS {
        let (y, uv) = nv12_frame(i);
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

/// `(duration seconds, codec names)` from ffprobe.
pub fn probe(path: &Path) -> (f64, Vec<String>) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_name",
        ])
        .args(["-of", "json"])
        .arg(path)
        .output()
        .expect("ffprobe runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let dur = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .expect("duration");
    let codecs = v["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .filter_map(|s| s["codec_name"].as_str().map(str::to_string))
        .collect();
    (dur, codecs)
}
