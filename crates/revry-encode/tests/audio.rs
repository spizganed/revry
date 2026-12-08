//! Video plus four Opus tracks through the encoders, the replay buffer and
//! the MKV muxer. No PipeWire: the audio is synthetic.

mod common;

use std::path::Path;
use std::process::Command;

use common::*;
use revry_encode::{
    AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder, DEFAULT_AUDIO_BITRATE, PixelFormat,
    Plane, ReplayBuffer, StreamParams, VideoFrame, mute_tracks, save_mkv,
};

const TITLES: [&str; 4] = ["Game", "Comms", "Mic", "Background"];
const BLOCK_NS: i64 = 20_000_000;

/// One 20 ms sine block of track `t`, block `k`.
fn sine_block(t: usize, k: i64) -> Vec<f32> {
    let freq = 220.0 * (t + 1) as f64;
    let mut out = Vec::with_capacity(AUDIO_FRAME * AUDIO_CHANNELS);
    for i in 0..AUDIO_FRAME as i64 {
        let n = k * AUDIO_FRAME as i64 + i;
        let v =
            (0.3 * (std::f64::consts::TAU * freq * n as f64 / f64::from(AUDIO_RATE)).sin()) as f32;
        out.extend([v, v]);
    }
    out
}

/// Encode `seconds` of video and 4 audio tracks into a buffer. Audio
/// starts 0.5 s before video. libx264 has a few frames of delay, so audio
/// packets reach the buffer before the video packets of the same time.
fn record_av(seconds: u32, buffer_seconds: u32) -> (ReplayBuffer, Vec<StreamParams>) {
    let mut venc = open_encoder(buffer_seconds);
    let mut aenc: Vec<AudioEncoder> = TITLES
        .iter()
        .enumerate()
        .map(|(i, t)| AudioEncoder::open(DEFAULT_AUDIO_BITRATE, i + 1, t).expect("libopus opens"))
        .collect();
    let buf = ReplayBuffer::new(buffer_seconds, 0);
    let frame_ns = 1_000_000_000 / i64::from(FPS);
    let start_ns: i64 = 10_000_000_000;
    let mut block = -25i64; // 0.5 s before video.
    for i in 0..seconds * FPS {
        let pts_ns = start_ns + i64::from(i) * frame_ns;
        while start_ns + block * BLOCK_NS <= pts_ns {
            for (t, e) in aenc.iter_mut().enumerate() {
                for p in e
                    .encode(start_ns + block * BLOCK_NS, &sine_block(t, block))
                    .expect("audio encode")
                {
                    buf.push(p);
                }
            }
            block += 1;
        }
        let (y, uv) = nv12_frame(i);
        let f = VideoFrame {
            width: WIDTH,
            height: HEIGHT,
            format: PixelFormat::Nv12,
            pts_ns,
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
        for p in venc.encode(&f).expect("encode") {
            buf.push(p);
        }
    }
    for p in venc.finish().expect("flush") {
        buf.push(p);
    }
    for e in &mut aenc {
        for p in e.finish().expect("audio flush") {
            buf.push(p);
        }
    }
    let mut params = vec![venc.stream_params().clone()];
    params.extend(aenc.iter().map(|e| e.stream_params().clone()));
    (buf, params)
}

struct ProbeStream {
    codec: String,
    title: Option<String>,
    language: Option<String>,
    start: f64,
}

fn probe_streams(path: &Path) -> (f64, Vec<ProbeStream>) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries"])
        .arg("format=duration:stream=codec_name,start_time:stream_tags=title,language")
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
    let streams = v["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .map(|s| ProbeStream {
            codec: s["codec_name"].as_str().unwrap_or_default().to_string(),
            title: s["tags"]["title"].as_str().map(str::to_string),
            language: s["tags"]["language"].as_str().map(str::to_string),
            start: s["start_time"]
                .as_str()
                .and_then(|x| x.parse().ok())
                .expect("start_time"),
        })
        .collect();
    (dur, streams)
}

#[test]
fn multitrack_mkv_save_and_mute() {
    let dir = tempfile::tempdir().unwrap();
    let (buf, params) = record_av(10, 5);
    let snap = buf.snapshot();
    assert_eq!(snap.packets[0].stream_index, 0);
    assert!(snap.packets[0].keyframe);
    let mkv = dir.path().join("clip.mkv");
    save_mkv(&snap, &params, &mkv).unwrap();
    let (dur, streams) = probe_streams(&mkv);
    assert!((5.0..=7.0).contains(&dur), "duration {dur}");
    let codecs: Vec<&str> = streams.iter().map(|s| s.codec.as_str()).collect();
    assert_eq!(codecs, ["h264", "opus", "opus", "opus", "opus"]);
    let titles: Vec<&str> = streams[1..]
        .iter()
        .map(|s| s.title.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(titles, TITLES);
    // The Matroska demuxer hides the language `und`: no tag means `und`.
    assert!(
        streams[1..]
            .iter()
            .all(|s| matches!(s.language.as_deref(), None | Some("und")))
    );
    for s in &streams[1..] {
        let d = (s.start - streams[0].start).abs();
        assert!(d <= 0.05, "{:?} starts {d} s from video", s.title);
    }

    // Drop the Comms track (stream 2) by stream copy.
    let muted = dir.path().join("muted.mkv");
    mute_tracks(&mkv, &muted, &[2]).unwrap();
    let (_, streams) = probe_streams(&muted);
    let codecs: Vec<&str> = streams.iter().map(|s| s.codec.as_str()).collect();
    assert_eq!(codecs, ["h264", "opus", "opus", "opus"]);
    let titles: Vec<&str> = streams[1..]
        .iter()
        .map(|s| s.title.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(titles, ["Game", "Mic", "Background"]);
}

#[test]
fn audio_block_size_is_checked() {
    let mut e = AudioEncoder::open(96_000, 1, "Mic").unwrap();
    assert!(e.encode(0, &[0.0; 10]).is_err());
    let mut n = 0;
    for k in 0..50 {
        n += e.encode(k * BLOCK_NS, &sine_block(0, k)).unwrap().len();
    }
    n += e.finish().unwrap().len();
    assert!(n >= 50, "{n} packets");
}
