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

/// A short software AV1 clip of coded size `w` x `h` whose last `pad` rows
/// are padding. The stream parameters carry the crop, as `av1_vaapi` does.
pub fn av1_padded_clip(w: u32, h: u32, pad: u32) -> (ReplayBuffer, StreamParams) {
    use revry_encode::TIME_BASE_DEN;
    let name = ["libsvtav1", "libaom-av1"]
        .into_iter()
        .find(|n| ffmpeg_next::encoder::find_by_name(n).is_some())
        .expect("a software AV1 encoder");
    ffmpeg_next::init().unwrap();
    let codec = ffmpeg_next::encoder::find_by_name(name).unwrap();
    let mut enc = ffmpeg_next::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
        .unwrap();
    enc.set_width(w);
    enc.set_height(h);
    enc.set_format(ffmpeg_next::format::Pixel::YUV420P);
    enc.set_time_base(ffmpeg_next::Rational(1, TIME_BASE_DEN));
    enc.set_frame_rate(Some(ffmpeg_next::Rational(30, 1)));
    enc.set_flags(ffmpeg_next::codec::Flags::GLOBAL_HEADER);
    let mut opts = ffmpeg_next::Dictionary::new();
    if name == "libsvtav1" {
        opts.set("preset", "12");
    } else {
        opts.set("cpu-used", "8");
    }
    let mut enc = enc.open_with(opts).unwrap();
    let mut params = StreamParams {
        parameters: ffmpeg_next::codec::Parameters::from(&enc),
        time_base: ffmpeg_next::Rational(1, TIME_BASE_DEN),
        title: None,
    };
    // The encoder reports the displayed height, as `av1_vaapi` does.
    // SAFETY: `params` owns a valid `AVCodecParameters`.
    unsafe { (*params.parameters.as_mut_ptr()).height = (h - pad) as i32 };
    params.set_crop(0, pad).unwrap();

    let buf = ReplayBuffer::new(5, 0);
    let mut pkt = ffmpeg_next::Packet::empty();
    let mut drain = |enc: &mut ffmpeg_next::encoder::Video| {
        while enc.receive_packet(&mut pkt).is_ok() {
            let pts = pkt.pts().unwrap_or(0);
            buf.push(revry_encode::EncodedPacket {
                stream_index: 0,
                data: pkt.data().unwrap_or_default().into(),
                pts,
                dts: pkt.dts().unwrap_or(pts),
                duration: i64::from(TIME_BASE_DEN) / 30,
                keyframe: pkt.is_key(),
            });
        }
    };
    for i in 0..8i64 {
        let mut f = ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, w, h);
        for p in 0..3 {
            f.data_mut(p).fill(60 + (i as u8) * 8);
        }
        f.set_pts(Some(i * i64::from(TIME_BASE_DEN) / 30));
        enc.send_frame(&f).unwrap();
        drain(&mut enc);
    }
    enc.send_eof().unwrap();
    drain(&mut enc);
    (buf, params)
}

/// Sample aspect ratio of the first video stream. `None` when the
/// container has no explicit ratio: square pixels.
pub fn probe_sar(path: &Path) -> Option<String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams"])
        .args(["-of", "json"])
        .arg(path)
        .output()
        .expect("ffprobe runs");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    v["streams"][0]["sample_aspect_ratio"]
        .as_str()
        .map(str::to_string)
}

/// `(width, coded height, bottom crop rows)` of the first video stream.
/// ffprobe reads the crop from the container as stream side data.
pub fn probe_video_size(path: &Path) -> (u32, u32, u32) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams"])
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
    let s = &v["streams"][0];
    let crop = s["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["side_data_type"] == "Frame Cropping")
        .map_or(0, |d| d["crop_bottom"].as_u64().unwrap_or(0));
    (
        s["width"].as_u64().unwrap() as u32,
        s["height"].as_u64().unwrap() as u32,
        crop as u32,
    )
}
