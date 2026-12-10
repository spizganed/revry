//! Export tests with libx264, libopus and ffmpeg.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use ffmpeg_next as ff;
use revry_encode::{
    AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, AudioEncoder, ExportError, ExportOptions, TrackEdit,
    export, save_mkv,
};

const SECONDS: u32 = 6;
const AMPLITUDE: f32 = 0.3;

/// 6 s of 720p video with two Opus sine tracks ("Game", "Mic"), as MKV.
fn make_source(path: &Path) {
    let (buf, vparams) = record(SECONDS, 10);
    let mut streams = vec![vparams];
    for (i, title) in ["Game", "Mic"].iter().enumerate() {
        let mut enc = AudioEncoder::open(128_000, i + 1, title).expect("libopus");
        let block_ns = 1_000_000_000 * AUDIO_FRAME as i64 / i64::from(AUDIO_RATE);
        for n in 0..(i64::from(SECONDS) * 1_000_000_000 / block_ns) {
            let mut s = Vec::with_capacity(AUDIO_FRAME * AUDIO_CHANNELS);
            for k in 0..AUDIO_FRAME {
                let t = (n as usize * AUDIO_FRAME + k) as f32 / AUDIO_RATE as f32;
                let v = (t * 440.0 * (i as f32 + 1.0) * std::f32::consts::TAU).sin() * AMPLITUDE;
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

fn run(src: &Path, out: &Path, opts: &ExportOptions) -> Result<Vec<f64>, ExportError> {
    let mut seen = Vec::new();
    export(
        src,
        out,
        opts,
        &mut |p| seen.push(p),
        &AtomicBool::new(false),
    )?;
    Ok(seen)
}

/// `(codec name, title)` of each stream.
fn streams(path: &Path) -> Vec<(String, Option<String>)> {
    ff::init().unwrap();
    let ictx = ff::format::input(path).unwrap();
    ictx.streams()
        .map(|s| {
            let par = s.parameters();
            (
                format!("{:?}", par.id()),
                revry_encode::stream_title(&s.metadata()),
            )
        })
        .collect()
}

/// Peak of the decoded samples of stream `index`, without the first and
/// the last 0.2 s (the codec rings there).
fn peak(path: &Path, index: usize) -> f32 {
    let all = decoded(path, index);
    let skip = AUDIO_RATE as usize / 5 * 2;
    assert!(all.len() > skip * 3, "too few samples: {}", all.len());
    all[skip..all.len() - skip]
        .iter()
        .fold(0.0f32, |m, v| m.max(v.abs()))
}

/// Peak of the interleaved stereo samples in `[from, to)` seconds.
fn peak_between(all: &[f32], from: f64, to: f64) -> f32 {
    let at = |t: f64| (t * f64::from(AUDIO_RATE)) as usize * 2;
    all[at(from)..at(to).min(all.len())]
        .iter()
        .fold(0.0f32, |m, v| m.max(v.abs()))
}

/// The decoded samples of stream `index` as 48 kHz stereo F32.
fn decoded(path: &Path, index: usize) -> Vec<f32> {
    use ff::format::Sample;
    use ff::format::sample::Type as T;
    let mut ictx = ff::format::input(path).unwrap();
    let par = ictx.stream(index).unwrap().parameters();
    let mut dec = ff::codec::context::Context::from_parameters(par)
        .unwrap()
        .decoder()
        .audio()
        .unwrap();
    let mut rs: Option<ff::software::resampling::Context> = None;
    let mut all: Vec<f32> = Vec::new();
    let mut take = |dec: &mut ff::decoder::Audio| {
        let mut f = ff::frame::Audio::empty();
        while dec.receive_frame(&mut f).is_ok() {
            if f.channel_layout().bits() == 0 {
                f.set_channel_layout(ff::ChannelLayout::default(i32::from(f.channels())));
            }
            let rs = rs.get_or_insert_with(|| {
                ff::software::resampling::Context::get(
                    f.format(),
                    f.channel_layout(),
                    f.rate(),
                    Sample::F32(T::Packed),
                    ff::ChannelLayout::STEREO,
                    AUDIO_RATE as u32,
                )
                .unwrap()
            });
            let mut out = ff::frame::Audio::new(
                Sample::F32(T::Packed),
                f.samples() + 1024,
                ff::ChannelLayout::STEREO,
            );
            out.set_rate(AUDIO_RATE as u32);
            rs.run(&f, &mut out).unwrap();
            all.extend_from_slice(&out.plane::<f32>(0)[..out.samples() * 2]);
        }
    };
    for (s, pkt) in ictx.packets() {
        if s.index() == index {
            dec.send_packet(&pkt).unwrap();
            take(&mut dec);
        }
    }
    dec.send_eof().unwrap();
    take(&mut dec);
    all
}

fn no_part_files(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!n.ends_with(".part"), "left over {n}");
    }
}

#[test]
fn trim_and_drop_one_track() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let opts = ExportOptions {
        range_ns: Some((2_000_000_000, 5_000_000_000)),
        audio: vec![TrackEdit {
            stream: 2,
            gain: 0.0,
        }],
    };
    let seen = run(&src, &out, &opts).expect("export");
    let (dur, _) = probe(&out);
    // 1 s GOP: the start snaps back by less than 1 s.
    assert!((3.0..=4.1).contains(&dur), "duration {dur}");
    let s = streams(&out);
    assert_eq!(s.len(), 2, "{s:?}");
    assert_eq!(s[0].0, "H264");
    assert_eq!(s[1], ("OPUS".into(), Some("Mix".into())));
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "not monotonic");
    assert_eq!(seen.last(), Some(&1.0));
    assert!(seen.len() <= 101);
    no_part_files(dir.path());
}

#[test]
fn save_mixes_all_tracks_into_one() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    for name in ["out.mkv", "out.mp4"] {
        let out = dir.path().join(name);
        run(&src, &out, &ExportOptions::default()).expect("export");
        let s = streams(&out);
        assert_eq!(s.len(), 2, "{s:?}");
        assert_eq!(s[0].0, "H264");
        assert_eq!(s[1], ("OPUS".into(), Some("Mix".into())));
        // Both 0.3 sines are in the mix: the peak is above one track.
        let p = peak(&out, 1);
        assert!((0.45..=0.7).contains(&p), "{name} peak {p}");
        let (dur, _) = probe(&out);
        assert!((dur - f64::from(SECONDS)).abs() <= 0.2, "duration {dur}");
    }
}

#[test]
fn muted_track_is_not_in_the_mix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let opts = ExportOptions {
        range_ns: None,
        audio: vec![TrackEdit {
            stream: 1,
            gain: 0.0,
        }],
    };
    run(&src, &out, &opts).expect("export");
    let s = streams(&out);
    assert_eq!(s.len(), 2, "{s:?}");
    // Only the 0.3 sine of "Mic" is left.
    let p = peak(&out, 1);
    assert!((0.25..=0.36).contains(&p), "peak {p}");
}

#[test]
fn gain_scales_one_track_in_the_mix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let opts = ExportOptions {
        range_ns: None,
        audio: vec![
            TrackEdit {
                stream: 1,
                gain: 0.0,
            },
            TrackEdit {
                stream: 2,
                gain: 0.5,
            },
        ],
    };
    run(&src, &out, &opts).expect("export");
    let p = peak(&out, 1);
    assert!((0.12..=0.2).contains(&p), "peak {p}");
}

#[test]
fn all_tracks_muted_leaves_no_audio() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let opts = ExportOptions {
        range_ns: None,
        audio: vec![
            TrackEdit {
                stream: 1,
                gain: 0.0,
            },
            TrackEdit {
                stream: 2,
                gain: 0.0,
            },
        ],
    };
    run(&src, &out, &opts).expect("export");
    let s = streams(&out);
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0].0, "H264");
}

#[test]
fn gain_above_one_is_limited() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    let opts = ExportOptions {
        range_ns: Some((1_000_000_000, 4_000_000_000)),
        audio: vec![TrackEdit {
            stream: 1,
            gain: 8.0,
        }],
    };
    run(&src, &out, &opts).expect("export");
    let after = peak(&out, 1);
    assert!((0.9..=1.3).contains(&after), "peak {after}");
}

#[test]
fn cancel_before_start() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let cancel = AtomicBool::new(true);
    let r = export(&src, &out, &ExportOptions::default(), &mut |_| {}, &cancel);
    assert!(matches!(r, Err(ExportError::Cancelled)), "{r:?}");
    assert!(!out.exists());
    no_part_files(dir.path());
}

#[test]
fn cancel_during_export_removes_part() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    let cancel = AtomicBool::new(false);
    let r = export(
        &src,
        &out,
        &ExportOptions::default(),
        &mut |p| {
            if p >= 0.2 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    );
    assert!(matches!(r, Err(ExportError::Cancelled)), "{r:?}");
    assert!(!out.exists());
    no_part_files(dir.path());
}

#[test]
fn existing_output_and_same_file_fail() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mkv");
    std::fs::write(&out, b"keep me").unwrap();
    let opts = ExportOptions::default();
    let e = run(&src, &out, &opts).unwrap_err();
    assert!(matches!(e, ExportError::Io { .. }), "{e:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"keep me");

    let before = std::fs::metadata(&src).unwrap().len();
    let e = run(&src, &src, &opts).unwrap_err();
    assert!(matches!(e, ExportError::Io { .. }), "{e:?}");
    assert_eq!(std::fs::metadata(&src).unwrap().len(), before);
    // Same file through another spelling.
    let alias = dir.path().join(".").join("src.mkv");
    assert!(run(&src, &alias, &opts).is_err());
    no_part_files(dir.path());
}

#[test]
fn progress_is_monotonic_and_ends_at_one() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let out = dir.path().join("out.mp4");
    let seen = run(&src, &out, &ExportOptions::default()).expect("export");
    assert!(seen.len() > 10, "{} calls", seen.len());
    assert!(seen.len() <= 101);
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "not increasing");
    assert_eq!(seen.last(), Some(&1.0));
}

#[test]
fn unwritable_folder_gives_eacces() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory modes");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_source(&src);
    let ro = dir.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    let e = run(&src, &ro.join("out.mkv"), &ExportOptions::default()).unwrap_err();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(e, ExportError::Io { .. }), "{e:?}");
    assert_eq!(e.errno(), Some(libc::EACCES));
}

/// An MKV with only audio. Each track is a list of `(start s, end s)`
/// spans with a sine of 0.3. Time outside the spans has no packets.
fn make_audio_source(path: &Path, tracks: &[&[(i64, i64)]]) {
    let buf = revry_encode::ReplayBuffer::new(30, 0);
    let mut streams = Vec::new();
    let block_ns = 1_000_000_000 * AUDIO_FRAME as i64 / i64::from(AUDIO_RATE);
    // Encode in time order, so the buffer takes the packets in order.
    let mut packets = Vec::new();
    for (i, spans) in tracks.iter().enumerate() {
        let mut enc = AudioEncoder::open(128_000, i, &format!("T{i}")).expect("libopus");
        for &(a, b) in *spans {
            for n in (a * 1_000_000_000 / block_ns)..(b * 1_000_000_000 / block_ns) {
                let s: Vec<f32> = (0..AUDIO_FRAME)
                    .flat_map(|k| {
                        let t = (n as usize * AUDIO_FRAME + k) as f32 / AUDIO_RATE as f32;
                        let v = (t * 440.0 * (i as f32 + 1.0) * std::f32::consts::TAU).sin() * 0.3;
                        [v, v]
                    })
                    .collect();
                packets.extend(enc.encode(n * block_ns, &s).expect("encode"));
            }
        }
        packets.extend(enc.finish().expect("flush"));
        streams.push(enc.stream_params().clone());
    }
    packets.sort_by_key(|p| p.pts);
    for p in packets {
        buf.push(p);
    }
    save_mkv(&buf.snapshot(), &streams, path).expect("save source");
}

#[test]
fn audio_only_input_exports_the_mix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_audio_source(&src, &[&[(0, 3)], &[(0, 3)]]);
    let out = dir.path().join("out.mkv");
    run(&src, &out, &ExportOptions::default()).expect("export");
    assert_eq!(streams(&out), vec![("OPUS".into(), Some("Mix".into()))]);
    let (dur, _) = probe(&out);
    assert!((dur - 3.0).abs() <= 0.2, "duration {dur}");
    let p = peak(&out, 0);
    assert!((0.45..=0.7).contains(&p), "peak {p}");
    // A range cuts an audio-only input too.
    let cut = dir.path().join("cut.mkv");
    let opts = ExportOptions {
        range_ns: Some((1_000_000_000, 2_000_000_000)),
        audio: Vec::new(),
    };
    run(&src, &cut, &opts).expect("export range");
    let (dur, _) = probe(&cut);
    assert!((dur - 1.0).abs() <= 0.2, "duration {dur}");
}

#[test]
fn gaps_and_an_early_end_keep_the_timing_of_the_mix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    // "Game" plays 0..5 s. "Mic" has 0..1 s and 2..3 s, then it ends.
    make_audio_source(&src, &[&[(0, 5)], &[(0, 1), (2, 3)]]);
    let out = dir.path().join("out.mkv");
    run(&src, &out, &ExportOptions::default()).expect("export");
    let (dur, _) = probe(&out);
    assert!((dur - 5.0).abs() <= 0.2, "duration {dur}");
    let all = decoded(&out, 0);
    // Both tracks (0.3 each) where both have data. The 440 Hz sine and the
    // 880 Hz sine add up to about 0.6 at their peaks.
    let both = [(0.3, 0.9), (2.2, 2.8)];
    // One track where the other has a gap or has ended.
    let one = [(1.2, 1.8), (3.3, 4.8)];
    for (a, b) in both {
        let p = peak_between(&all, a, b);
        assert!((0.45..=0.7).contains(&p), "{a}..{b} s: {p}");
    }
    for (a, b) in one {
        let p = peak_between(&all, a, b);
        assert!((0.25..=0.36).contains(&p), "{a}..{b} s: {p}");
    }
}
