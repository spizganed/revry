use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use revry_core::ipc::{Request, Response, read_frame, write_frame};
use revry_core::{CaptureMode, Config};
use revry_daemon::pipeline::SyntheticVideo;
use revry_daemon::{Daemon, Options, bind, run};

fn call(stream: &mut UnixStream, req: &Request) -> Response {
    write_frame(stream, req).unwrap();
    read_frame(stream).unwrap()
}

fn ffprobe(path: &Path, entries: &str) -> Vec<String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entries])
        .args(["-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .expect("ffprobe runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn options(save_dir: &Path, mode: CaptureMode) -> Options {
    Options {
        config: Config {
            save_dir: save_dir.to_path_buf(),
            capture: mode,
            save_cue: false,
            ..Config::default()
        },
        synthetic: Some(SyntheticVideo {
            width: 640,
            height: 360,
            fps: 30,
        }),
        buffer_seconds: Some(3),
        desktop: false,
        job_exe: Some(env!("CARGO_BIN_EXE_revry-daemon").into()),
    }
}

/// Full loop on the synthetic source: buffer, clip, probe, pause.
#[test]
fn synthetic_clip_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("run").join("daemon.sock");
    let clips = tmp.path().join("clips");
    let listener = bind(&sock).unwrap();
    let daemon = Daemon::new(
        &options(&clips, CaptureMode::default()),
        Arc::new(AtomicBool::new(false)),
    );
    let server = {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || run(&listener, &d, false))
    };

    std::thread::sleep(Duration::from_secs(5));
    let mut c = UnixStream::connect(&sock).unwrap();
    let Response::Status(s) = call(&mut c, &Request::Status) else {
        panic!("no status");
    };
    assert!(s.buffering && !s.paused, "{s:?}");
    assert!(s.buffer_seconds >= 3, "{s:?}");

    let path = match call(&mut c, &Request::Clip) {
        Response::Clip(p) => p,
        other => panic!("clip failed: {other:?}"),
    };
    assert!(path.starts_with(&clips));
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("Revry_") && name.ends_with(".mkv"),
        "{name}"
    );
    let codecs = ffprobe(&path, "stream=codec_name");
    assert_eq!(codecs, ["h264", "opus", "opus", "opus", "opus"]);
    let dur: f64 = ffprobe(&path, "format=duration")[0].parse().unwrap();
    assert!((3.0..=5.0).contains(&dur), "duration {dur}");

    // A second daemon must not take over a live socket.
    assert!(bind(&sock).is_err());

    assert_eq!(call(&mut c, &Request::Pause), Response::Ok);
    let Response::Status(s) = call(&mut c, &Request::Status) else {
        panic!("no status");
    };
    assert!(s.paused && !s.buffering, "{s:?}");
    // The buffer stays readable while paused.
    let r = call(&mut c, &Request::Clip);
    assert!(matches!(r, Response::Clip(_)), "{r:?}");

    // Resume answers at once; the controller starts the pipeline.
    assert_eq!(call(&mut c, &Request::Resume), Response::Ok);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let s = loop {
        let Response::Status(s) = call(&mut c, &Request::Status) else {
            panic!("no status");
        };
        if s.buffering || std::time::Instant::now() > deadline {
            break s;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!s.paused && s.buffering, "{s:?}");

    assert_eq!(call(&mut c, &Request::Shutdown), Response::Ok);
    server.join().unwrap();
}

/// Manual mode starts paused; a clip before any content is an error.
#[test]
fn manual_mode_starts_paused() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(
        &options(tmp.path(), CaptureMode::Manual),
        Arc::new(AtomicBool::new(false)),
    );
    daemon.reconcile();
    let s = daemon.status();
    assert!(s.paused && !s.buffering);
    assert!(matches!(
        daemon.handle_request(&Request::Clip),
        Response::Error(_)
    ));
    daemon.shutdown();
}

/// Allowlist mode waits for an app.
#[test]
fn allowlist_waits_for_app() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(
        &options(
            tmp.path(),
            CaptureMode::Allowlist {
                apps: vec!["no-such-game".into()],
            },
        ),
        Arc::new(AtomicBool::new(false)),
    );
    daemon.reconcile();
    assert!(!daemon.status().buffering);
    daemon.set_wanted(true);
    assert!(daemon.status().buffering);
    daemon.set_wanted(false);
    assert!(!daemon.status().buffering);
    daemon.shutdown();
}

#[test]
fn stale_socket_is_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("daemon.sock");
    // Bind a stream socket but do not listen, then close it. A listener is
    // not safe here: a test that forks at the same time keeps the fd open
    // until exec, so connect can succeed.
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: plain libc calls on a local fd and a zeroed sockaddr_un. The
    // path is shorter than sun_path (tempdir under /tmp).
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, s) in addr.sun_path.iter_mut().zip(c_path.as_bytes()) {
            *d = *s as libc::c_char;
        }
        let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        assert_eq!(libc::bind(fd, (&raw const addr).cast(), len), 0);
        libc::close(fd);
    }
    assert!(path.exists());
    bind(&path).unwrap();
}

/// Two clips at the same time get two different files.
#[test]
fn concurrent_clips_use_different_files() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(
        &options(tmp.path(), CaptureMode::default()),
        Arc::new(AtomicBool::new(false)),
    );
    daemon.reconcile();
    std::thread::sleep(Duration::from_secs(4));
    let jobs: Vec<_> = (0..3)
        .map(|_| {
            let d = Arc::clone(&daemon);
            std::thread::spawn(move || d.clip())
        })
        .collect();
    let paths: Vec<_> = jobs
        .into_iter()
        .map(|j| j.join().unwrap().expect("clip saved"))
        .collect();
    let unique: std::collections::HashSet<_> = paths.iter().collect();
    assert_eq!(unique.len(), paths.len(), "{paths:?}");
    daemon.shutdown();
}

#[test]
fn shrink_rejects_bad_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(
        &options(tmp.path(), CaptureMode::Manual),
        Arc::new(AtomicBool::new(false)),
    );
    let missing = Request::Shrink {
        input: tmp.path().join("none.mkv"),
        target_mb: 10,
    };
    assert!(matches!(
        daemon.handle_request(&missing),
        Response::Error(e) if e.contains("not a file")
    ));
    let zero = Request::Shrink {
        input: tmp.path().to_path_buf(),
        target_mb: 0,
    };
    assert!(matches!(daemon.handle_request(&zero), Response::Error(_)));
}

fn make_input(path: &Path, size: &str, seconds: &str) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size={size}:rate=30"))
        .args([
            "-t",
            seconds,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg runs")
        .success();
    assert!(ok);
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The Shrink job runs in a child process and writes the output.
#[test]
fn shrink_runs_in_a_child_process() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("in.mp4");
    make_input(&input, "640x360", "3");
    let daemon = Daemon::new(
        &options(tmp.path(), CaptureMode::Manual),
        Arc::new(AtomicBool::new(false)),
    );
    let Response::Shrunk(out) = daemon.handle_request(&Request::Shrink {
        input: input.clone(),
        target_mb: 1,
    }) else {
        panic!("shrink failed");
    };
    assert_eq!(out.file_name().unwrap(), "in_1mb.mp4");
    assert!(std::fs::metadata(&out).unwrap().len() <= 1_000_000);
    assert_eq!(dir_names(tmp.path()), ["in.mp4", "in_1mb.mp4"]);
    daemon.shutdown();
}

/// A failed job leaves no output and no temporary file.
#[test]
fn failed_shrink_leaves_no_output_file() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("bad.mkv");
    std::fs::write(&input, b"not a video").unwrap();
    let daemon = Daemon::new(
        &options(tmp.path(), CaptureMode::Manual),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(daemon.shrink(&input, 10, &|| false).is_err());
    assert_eq!(dir_names(tmp.path()), ["bad.mkv"]);
    daemon.shutdown();
}

/// A client that leaves ends the child. No output, no temporary file.
#[test]
fn cancelled_shrink_removes_temp_files() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("long.mp4");
    make_input(&input, "1280x720", "60");
    let daemon = Daemon::new(
        &options(tmp.path(), CaptureMode::Manual),
        Arc::new(AtomicBool::new(false)),
    );
    let start = std::time::Instant::now();
    let gone = || start.elapsed() > Duration::from_secs(2);
    let err = daemon.shrink(&input, 20, &gone).unwrap_err();
    assert!(err.contains("cancelled"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(dir_names(tmp.path()), ["long.mp4"]);
    daemon.shutdown();
}
