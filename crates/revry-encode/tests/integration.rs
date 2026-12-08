//! End-to-end tests with libx264 and ffprobe.

mod common;

use std::time::Instant;

use common::*;
use revry_encode::{
    Container, EncodeError, PixelFormat, Plane, VideoFrame, mute_tracks, save, save_mkv, trim,
};

#[test]
fn save_and_trim() {
    let dir = tempfile::tempdir().unwrap();
    let (buf, params) = record(10, 5);
    let snap = buf.snapshot();
    assert!(snap.packets[0].keyframe);

    let mkv = dir.path().join("clip.mkv");
    save_mkv(&snap, std::slice::from_ref(&params), &mkv).unwrap();
    let (dur, codecs) = probe(&mkv);
    assert!((5.0..=7.0).contains(&dur), "duration {dur}");
    assert_eq!(codecs, ["h264"]);

    let mp4 = dir.path().join("clip.mp4");
    save(&snap, std::slice::from_ref(&params), &mp4, Container::Mp4).unwrap();
    let (dur, codecs) = probe(&mp4);
    assert!((5.0..=7.0).contains(&dur), "mp4 duration {dur}");
    assert_eq!(codecs, ["h264"]);

    let cut = dir.path().join("cut.mkv");
    let t = Instant::now();
    trim(&mkv, &cut, 1_000_000_000, 3_000_000_000).unwrap();
    let took = t.elapsed();
    assert!(took.as_secs_f64() < 1.0, "trim took {took:?}");
    let (dur, codecs) = probe(&cut);
    assert!((1.8..=2.3).contains(&dur), "trim duration {dur}");
    assert_eq!(codecs, ["h264"]);

    // Mute nothing: same content. Mute the only track: nothing to write.
    let copy = dir.path().join("copy.mp4");
    mute_tracks(&mkv, &copy, &[]).unwrap();
    let (dur, _) = probe(&copy);
    // The 1 ms Matroska time base rounds each 33.3 ms frame down.
    assert!((4.95..=7.0).contains(&dur), "copy duration {dur}");
    let none = dir.path().join("none.mkv");
    assert!(matches!(
        mute_tracks(&mkv, &none, &[0]),
        Err(EncodeError::Empty)
    ));
}

#[test]
fn bgra_input_converts() {
    let mut enc = open_encoder(5);
    let data = vec![0x80u8; (WIDTH * HEIGHT * 4) as usize];
    let mut n = 0;
    for i in 0..10 {
        let f = VideoFrame {
            width: WIDTH,
            height: HEIGHT,
            format: PixelFormat::Bgra,
            pts_ns: i * 33_333_333,
            planes: vec![Plane {
                data: &data,
                stride: WIDTH as usize * 4,
            }],
        };
        n += enc.encode(&f).unwrap().len();
    }
    n += enc.finish().unwrap().len();
    assert_eq!(n, 10);
}

#[test]
fn wrong_plane_count_is_rejected() {
    let mut enc = open_encoder(5);
    let data = vec![0u8; (WIDTH * HEIGHT) as usize];
    let f = VideoFrame {
        width: WIDTH,
        height: HEIGHT,
        format: PixelFormat::Nv12,
        pts_ns: 0,
        planes: vec![Plane {
            data: &data,
            stride: WIDTH as usize,
        }],
    };
    assert!(enc.encode(&f).is_err());
}
