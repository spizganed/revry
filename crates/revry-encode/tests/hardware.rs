//! Real-GPU NVENC tests. Run on a machine with an NVIDIA GPU:
//! `cargo test -p revry-encode --test hardware -- --ignored --nocapture`.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use common::{nv12_frame, probe};
use revry_core::{GpuProfile, ProfileSet, Vendor};
use revry_encode::{
    BackendPreference, Container, Encoder, PixelFormat, Plane, ReplayBuffer, ShrinkOptions,
    ShrinkTarget, StreamParams, VideoFrame, candidates, save, shrink,
};

const W: u32 = 1920;
const H: u32 = 1080;
const FPS: u32 = 60;
const SECONDS: u32 = 5;

/// One GPU test at a time. NVIDIA driver bug (620.85, also reported for
/// 620.70): when the process frees an NVENC session younger than about 2 s
/// while an other NVENC session is open, a `libnvcuvid` worker thread reads
/// freed memory (SIGSEGV at `libnvcuvid.so.1+0x1b031`). Plain FFmpeg C code
/// with two threads shows the same crash. A lock around open and close does
/// not prevent it, so the tests do not overlap at all.
static GPU: Mutex<()> = Mutex::new(());

fn gpu() -> MutexGuard<'static, ()> {
    GPU.lock().unwrap_or_else(|e| e.into_inner())
}

fn turing() -> GpuProfile {
    ProfileSet::builtin()
        .resolve(Vendor::Nvidia, "turing", None)
        .expect("built-in turing profile")
        .clone()
}

fn open(p: &GpuProfile) -> Encoder {
    let c = candidates(p, u32::MAX, BackendPreference::Auto).expect("candidates");
    Encoder::open(&c, W, H, FPS).expect("an NVENC candidate opens")
}

/// NV12 frame of 1080p: a moving gradient with a little noise.
fn frame_nv12(i: u32, noise: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = (W as usize, H as usize);
    let mut y = vec![0u8; w * h];
    for (r, row) in y.chunks_mut(w).enumerate() {
        let off = (r * 7 + i as usize * 131) % (noise.len() - w);
        for (c, px) in row.iter_mut().enumerate() {
            *px = ((c + r + i as usize * 4) as u8).wrapping_add(noise[off + c] & 0x03);
        }
    }
    let uv = vec![(128 + (i % 64)) as u8; w * h / 2];
    (y, uv)
}

fn noise() -> Vec<u8> {
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    (0..W as usize * 600)
        .map(|_| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng as u8
        })
        .collect()
}

/// Encode `SECONDS` of frames. Returns the buffer, stream params, encoder
/// name and encode fps.
fn record(format: PixelFormat, noisy: bool) -> (ReplayBuffer, StreamParams, &'static str, f64) {
    let p = turing();
    let mut enc = open(&p);
    let buf = ReplayBuffer::new(SECONDS * 2, 0);
    let frame_ns = 1_000_000_000 / i64::from(FPS);
    let nz = noise();
    let mut busy = std::time::Duration::ZERO;
    for i in 0..SECONDS * FPS {
        let (y, uv) = if noisy {
            frame_nv12(i, &nz)
        } else {
            nv12_frame_1080(i)
        };
        let bgra;
        let planes = match format {
            PixelFormat::Nv12 => vec![
                Plane {
                    data: &y,
                    stride: W as usize,
                },
                Plane {
                    data: &uv,
                    stride: W as usize,
                },
            ],
            PixelFormat::Bgra => {
                bgra = y
                    .iter()
                    .flat_map(|&v| [v, 255 - v, v / 2, 255])
                    .collect::<Vec<u8>>();
                vec![Plane {
                    data: &bgra,
                    stride: W as usize * 4,
                }]
            }
        };
        let f = VideoFrame {
            width: W,
            height: H,
            format,
            pts_ns: i64::from(i) * frame_ns,
            planes,
        };
        let t = Instant::now();
        let pkts = enc.encode(&f).expect("encode");
        busy += t.elapsed();
        for pk in pkts {
            buf.push(pk);
        }
    }
    for pk in enc.finish().expect("flush") {
        buf.push(pk);
    }
    let fps = f64::from(SECONDS * FPS) / busy.as_secs_f64();
    let name = enc.candidate().encoder;
    (buf, enc.stream_params().clone(), name, fps)
}

/// A 1080p NV12 gradient. `common::nv12_frame` is 720p, so build it here.
fn nv12_frame_1080(i: u32) -> (Vec<u8>, Vec<u8>) {
    let _ = nv12_frame; // the 720p helper is not usable at 1080p
    let (w, h) = (W as usize, H as usize);
    let mut y = vec![0u8; w * h];
    for (r, row) in y.chunks_mut(w).enumerate() {
        for (c, px) in row.iter_mut().enumerate() {
            *px = ((c + r + i as usize * 4) & 0xff) as u8;
        }
    }
    (y, vec![(128 + (i % 64)) as u8; w * h / 2])
}

/// `(codec, width, height, first packet is a keyframe)` of the video stream.
fn probe_video(path: &Path) -> (String, u64, u64, bool) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_streams", "-show_packets", "-read_intervals", "%+#1"])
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
    let key = v["packets"][0]["flags"]
        .as_str()
        .is_some_and(|f| f.starts_with('K'));
    (
        s["codec_name"].as_str().unwrap().to_string(),
        s["width"].as_u64().unwrap(),
        s["height"].as_u64().unwrap(),
        key,
    )
}

fn encode_and_save(format: PixelFormat) {
    let expect = match turing().recommended.codec.as_str() {
        "hevc" => ("hevc_nvenc", "hevc"),
        _ => ("h264_nvenc", "h264"),
    };
    let (buf, params, name, fps) = record(format, false);
    println!("{format:?}: {name}, {fps:.1} fps encode (1080p{FPS})");
    assert!(name.contains("nvenc"), "encoder {name}");
    assert_eq!(name, expect.0);
    let snap = buf.snapshot();
    assert!(snap.packets[0].keyframe);
    let dir = tempfile::tempdir().unwrap();
    for (file, container) in [("out.mkv", Container::Mkv), ("out.mp4", Container::Mp4)] {
        let path = dir.path().join(file);
        save(&snap, std::slice::from_ref(&params), &path, container).expect("save");
        let (codec, w, h, key) = probe_video(&path);
        let (dur, _) = probe(&path);
        println!("{format:?} {file}: {codec} {w}x{h} {dur:.2}s keyframe_first={key}");
        assert_eq!(codec, expect.1);
        assert_eq!((w, h), (u64::from(W), u64::from(H)));
        assert!((dur - f64::from(SECONDS)).abs() <= 0.2, "duration {dur}");
        assert!(key, "first packet is not a keyframe");
    }
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn turing_encodes_nv12() {
    let _gpu = gpu();
    encode_and_save(PixelFormat::Nv12);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn turing_encodes_bgra() {
    let _gpu = gpu();
    encode_and_save(PixelFormat::Bgra);
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn turing_shrinks_to_targets() {
    let _gpu = gpu();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    let (buf, params, _, _) = record(PixelFormat::Nv12, true);
    save(&buf.snapshot(), &[params], &src, Container::Mkv).expect("save source");
    let src_size = std::fs::metadata(&src).unwrap().len();
    println!("source: {src_size} bytes");
    for mb in [1.0f64, 10.0] {
        let out = dir.path().join(format!("out{mb}.mp4"));
        let opts = ShrinkOptions::new(turing(), ShrinkTarget::SizeMb(mb));
        let start = Instant::now();
        let r = shrink(&src, &out, &opts, &mut |_| {}, &AtomicBool::new(false)).expect("shrink");
        let size = std::fs::metadata(&out).unwrap().len();
        println!(
            "shrink {mb} MB: {size} bytes, {} in {:.1}s, encoder {}, two_pass {}, retries {}",
            r.output_bytes,
            start.elapsed().as_secs_f64(),
            r.encoder,
            r.two_pass,
            r.retries
        );
        assert!(size as f64 <= mb * 1_000_000.0, "output {size} bytes");
        assert!(r.encoder.contains("nvenc"), "encoder {}", r.encoder);
        let (codec, w, h, _) = probe_video(&out);
        assert_eq!((w, h), (u64::from(W), u64::from(H)));
        println!("  output codec {codec}");
    }
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn every_option_set_opens() {
    let _gpu = gpu();
    let cands = candidates(&turing(), u32::MAX, BackendPreference::Auto).expect("candidates");
    let mut failed = Vec::new();
    let mut opened = 0;
    for c in &cands {
        for set in &c.option_sets {
            let one = [revry_encode::Candidate {
                option_sets: vec![set.clone()],
                ..c.clone()
            }];
            match Encoder::open(&one, W, H, FPS) {
                Ok(_) => {
                    opened += 1;
                    println!("opened {} {set:?}", c.encoder);
                }
                Err(e) => {
                    println!("FAILED {} {set:?}: {e}", c.encoder);
                    failed.push(c.encoder);
                }
            }
        }
    }
    assert!(opened > 0, "no option set opened");
    assert!(failed.is_empty(), "failed: {failed:?}");
}

#[test]
#[ignore = "needs an NVIDIA GPU"]
fn probe_reports_nvenc_caps() {
    let _gpu = gpu();
    let started = Instant::now();
    let caps = revry_encode::probe(Vendor::Nvidia).expect("an NVENC encoder opens");
    println!("probe: {caps:?} in {:?}", started.elapsed());
    assert!(caps.h264 && caps.hevc, "every NVENC GPU has H.264 and HEVC");
    assert!(caps.max_bframes <= 2);
    // The probe leaves no session open: the recording encoder opens next.
    let p = turing();
    let generation = caps.generation(Vendor::Nvidia).expect("a generation");
    println!("generation: {generation}");
    let mut p = ProfileSet::builtin()
        .resolve(Vendor::Nvidia, generation, None)
        .unwrap_or(&p)
        .clone();
    p.recommended.b_frames = revry_core::effective_b_frames(&p, caps.max_bframes);
    drop(open(&p));
}
