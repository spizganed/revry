//! UI integration tests: the real `RevryApp` in a headless window.

use std::path::Path;
use std::time::Duration;

use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Entity, TestAppContext, WindowBounds, WindowOptions,
    px, size,
};
use revry_ui::daemon::DaemonState;
use revry_ui::edit::SaveBlock;
use revry_ui::prefs::Prefs;
use revry_ui::tokens::{Look, ThemeName};
use revry_ui::ui::{self, DeckTab, ThemeDaylightPaper};
use revry_ui::{AppOptions, RevryApp};

fn options(save_dir: &Path, cache: &Path) -> AppOptions {
    AppOptions {
        save_dir: save_dir.to_path_buf(),
        config_error: None,
        hotkey: "Alt+F10".into(),
        socket: save_dir.join("no-daemon.sock"),
        daemon_program: "/nonexistent/revry-daemon".into(),
        thumbs_dir: cache.to_path_buf(),
        prefs_path: None,
        prefs: Prefs::default(),
        background: false,
        open: None,
        bench: None,
    }
}

async fn open(opts: AppOptions, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<RevryApp>) {
    cx.update(|cx| ui::init(&opts, cx));
    cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1280.), px(800.)),
                ))),
                ..Default::default()
            },
            cx,
            move |window, cx| cx.new(|cx| RevryApp::new(opts, window, cx)),
        )
    })
    .await
    .expect("open test window")
}

/// A clip file. The bytes are not video, so its thumbnail fails, which the
/// row must survive.
fn clip(dir: &Path, name: &str, age_secs: u64) {
    let path = dir.join(name);
    std::fs::write(&path, b"not a video").unwrap();
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

#[gpui_kit::test]
async fn empty_library_says_how_to_save_a_clip(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (handle, app) = open(options(dir.path(), cache.path()), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("library-empty").visible());
        assert!(window.find("stage-empty").visible());
        assert!(window.try_find("clip-count").is_some());
        // No daemon: the footer offers Start.
        assert!(window.find("status-text").visible());
        assert!(window.find("daemon-action").visible());
    })
    .unwrap();
    cx.update(|cx| assert!(app.read(cx).clips().is_empty()));
}

#[gpui_kit::test]
async fn arrow_keys_select_and_open_clips(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    clip(dir.path(), "Revry_2026-12-09_14-03-22.mkv", 30);
    clip(dir.path(), "Revry_2026-12-09_14-05-00.mkv", 10);
    clip(
        dir.path(),
        &format!("{}.mkv", "very long name ".repeat(12)),
        60,
    );
    let (handle, app) = open(options(dir.path(), cache.path()), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("library-empty").is_none());
        assert!(window.find("stage-pick").visible());
        window.press("down", cx);
        window.press("down", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(app.clips().len(), 3);
        let second = &app.clips()[1];
        assert_eq!(second.title, "Replay 14:03:22");
        assert_eq!(app.selected(), Some(second.path.as_path()));
        let stage = app.stage().read(cx);
        assert_eq!(
            stage.clip().map(|c| c.title.as_ref()),
            Some("Replay 14:03:22")
        );
    });
    cx.update_window(handle, |_, window, cx| {
        window.press("up", cx);
        // Up at the first clip stays there.
        window.press("up", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected(), Some(app.clips()[0].path.as_path()));
    });
}

#[gpui_kit::test]
async fn sidebar_collapses_to_a_rail_and_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    cx.update(|cx| cx.set_reduce_motion(true));
    let (handle, app) = open(options(dir.path(), cache.path()), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-rail").is_none());
        window.click("sidebar-toggle", cx);
        assert!(window.find("sidebar-rail").visible());
        window.press("ctrl-b", cx);
        assert!(window.try_find("sidebar-rail").is_none());
    })
    .unwrap();
    cx.update(|cx| assert!(!app.read(cx).sidebar_collapsed()));
}

#[gpui_kit::test]
async fn daemon_states_change_the_footer(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (handle, app) = open(options(dir.path(), cache.path()), cx).await;
    let info = revry_core::ipc::StatusInfo {
        buffering: true,
        paused: false,
        halted: false,
        buffer_seconds: 60,
        retained_seconds: 0,
        drops: 0,
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| app.on_daemon(DaemonState::Running(info), cx));
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // Recording: no action, no Start button.
        assert!(window.try_find("daemon-action").is_none());
    })
    .unwrap();
    cx.update(|cx| {
        app.update(cx, |app, cx| app.on_daemon(DaemonState::NotRunning, cx));
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("daemon-action").visible());
        // Start with a missing binary reports the error, not a crash.
        window.click("daemon-action", cx);
    })
    .unwrap();
}

#[gpui_kit::test]
async fn theme_action_changes_the_look(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (handle, _app) = open(options(dir.path(), cache.path()), cx).await;
    cx.update(|cx| assert_eq!(Look::global(cx).theme, ThemeName::StudioCharcoal));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(ThemeDaylightPaper), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(Look::global(cx).theme, ThemeName::DaylightPaper));
}

/// A real clip: `secs` of 320x180 MPEG-4 video at 30 fps with a keyframe
/// each 0.5 s, in MKV. No audio.
fn video_clip(path: &Path, secs: u32) {
    use ff::format::Pixel;
    use ffmpeg_next as ff;
    const FPS: i32 = 30;
    let (w, h) = (320, 180);
    ff::init().unwrap();
    let mut octx = ff::format::output(path).unwrap();
    let codec = ff::encoder::find(ff::codec::Id::MPEG4).expect("mpeg4 encoder");
    let global = octx
        .format()
        .flags()
        .contains(ff::format::Flags::GLOBAL_HEADER);
    let mut enc = ff::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
        .unwrap();
    enc.set_width(w);
    enc.set_height(h);
    enc.set_format(Pixel::YUV420P);
    enc.set_time_base(ff::Rational(1, FPS));
    enc.set_frame_rate(Some(ff::Rational(FPS, 1)));
    enc.set_gop(15);
    if global {
        enc.set_flags(ff::codec::Flags::GLOBAL_HEADER);
    }
    let mut enc = enc.open_as(codec).unwrap();
    let index = {
        let mut ost = octx.add_stream(codec).unwrap();
        ost.set_parameters(&enc);
        ost.set_time_base(ff::Rational(1, FPS));
        ost.index()
    };
    octx.write_header().unwrap();
    let ost_tb = octx.stream(index).unwrap().time_base();
    let drain = |enc: &mut ff::encoder::Video, octx: &mut ff::format::context::Output| {
        let mut pkt = ff::Packet::empty();
        while enc.receive_packet(&mut pkt).is_ok() {
            pkt.set_stream(index);
            pkt.rescale_ts(ff::Rational(1, FPS), ost_tb);
            pkt.write_interleaved(octx).unwrap();
        }
    };
    let mut frame = ff::frame::Video::new(Pixel::YUV420P, w, h);
    for n in 0..secs * FPS as u32 {
        // A moving gradient: P-frames code it well, so only the GOP
        // start is a keyframe.
        let stride = frame.stride(0);
        for (i, px) in frame.data_mut(0).iter_mut().enumerate() {
            *px = ((i % stride + i / stride) as u32 + n * 2) as u8;
        }
        frame.data_mut(1).fill(128);
        frame.data_mut(2).fill(128);
        frame.set_pts(Some(i64::from(n)));
        enc.send_frame(&frame).unwrap();
        drain(&mut enc, &mut octx);
    }
    enc.send_eof().unwrap();
    drain(&mut enc, &mut octx);
    octx.write_trailer().unwrap();
}

/// Render until `done` is true. The decoder, the loader and Save run on
/// real threads, so this waits in real time (at most 10 s).
fn wait_for(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    app: &Entity<RevryApp>,
    what: &str,
    mut done: impl FnMut(&RevryApp, &App) -> bool,
) {
    for _ in 0..1000 {
        cx.run_until_parked();
        let stage = cx.update(|cx| app.read(cx).stage().clone());
        cx.update(|cx| stage.update(cx, |_, cx| cx.notify()));
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        if cx.update(|cx| done(app.read(cx), cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

/// Open the only clip of `dir` and wait for its first frame.
async fn open_clip(
    dir: &Path,
    cache: &Path,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<RevryApp>) {
    let (handle, app) = open(options(dir, cache), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("down", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the first frame", |app, cx| {
        let stage = app.stage().read(cx);
        stage.is_ready() && stage.trim().is_some()
    });
    (handle, app)
}

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

#[gpui_kit::test]
async fn trim_keys_set_in_and_out_and_save_writes_a_new_clip(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let source = dir.path().join("Revry_2026-12-09_14-03-22.mkv");
    video_clip(&source, 3);
    let (handle, app) = open_clip(dir.path(), cache.path(), cx).await;

    // Nothing changed: Save is disabled and says why.
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).stage().read(cx).save_block(),
            Some(SaveBlock::NoChange)
        );
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let save = window.find("save");
        assert_eq!(save.disabled(), Some(true));
        assert!(save.description().unwrap().contains("Nothing to save yet"));
        assert!(window.find("strip").visible());
    })
    .unwrap();

    // I at 1.2 s snaps back to the keyframe at 1.0 s; O at 2.5 s stays.
    let stage = cx.update(|cx| app.read(cx).stage().clone());
    cx.update(|cx| stage.update(cx, |s, cx| s.seek(secs(1.2), cx)));
    cx.update_window(handle, |_, window, cx| window.press("i", cx))
        .unwrap();
    wait_for(cx, handle, &app, "In to snap to the keyframe", |app, cx| {
        app.stage()
            .read(cx)
            .trim()
            .is_some_and(|t| t.start().abs_diff(secs(1.0)) < secs(0.02))
    });
    cx.update(|cx| stage.update(cx, |s, cx| s.seek(secs(2.5), cx)));
    cx.update_window(handle, |_, window, cx| window.press("o", cx))
        .unwrap();
    cx.update(|cx| {
        let trim = stage.read(cx).trim().unwrap();
        assert!(trim.end().abs_diff(secs(2.5)) < secs(0.02));
        assert_eq!(stage.read(cx).save_block(), None);
    });
    // J and L keep seeking; the range stays.
    cx.update_window(handle, |_, window, cx| {
        window.press("j", cx);
        window.render_frame(cx);
        assert_ne!(window.find("save").disabled(), Some(true));
    })
    .unwrap();
    cx.update(|cx| assert!(stage.read(cx).trim().unwrap().end() > secs(2.4)));

    // Ctrl+S writes `<stem>_edit.mkv`, and the new clip gets selected.
    cx.update_window(handle, |_, window, cx| window.press("ctrl-s", cx))
        .unwrap();
    let edited = dir.path().join("Revry_2026-12-09_14-03-22_edit.mkv");
    wait_for(cx, handle, &app, "the saved clip", |app, _| {
        app.selected() == Some(edited.as_path())
    });
    assert!(source.exists());
    let len = revry_ui::media::probe_duration(&edited).unwrap();
    assert!(len < secs(2.0), "saved length {len:?}");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("snack-text").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn audio_tab_and_format_override(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    video_clip(&dir.path().join("clip.mkv"), 1);
    let (handle, app) = open_clip(dir.path(), cache.path(), cx).await;
    let stage = cx.update(|cx| app.read(cx).stage().clone());
    cx.update_window(handle, |_, window, cx| window.press("ctrl-2", cx))
        .unwrap();
    wait_for(cx, handle, &app, "the audio facts", |app, cx| {
        app.stage().read(cx).tab() == DeckTab::Audio
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("audio-empty").visible());
        // F switches the format; a new format alone is a change to save.
        window.press("f", cx);
    })
    .unwrap();
    cx.update(|cx| assert_eq!(stage.read(cx).save_block(), None));
    cx.update_window(handle, |_, window, cx| {
        window.click("tab-trim", cx);
        window.render_frame(cx);
        assert!(window.find(("format", 1usize)).visible());
    })
    .unwrap();
    cx.update(|cx| assert_eq!(stage.read(cx).tab(), DeckTab::Trim));
}

#[gpui_kit::test]
async fn shrink_needs_the_daemon_and_opens_a_popover(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    video_clip(&dir.path().join("clip.mkv"), 1);
    let (handle, app) = open_clip(dir.path(), cache.path(), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let shrink = window.find("shrink");
        assert_eq!(shrink.disabled(), Some(true));
        assert!(
            shrink
                .description()
                .unwrap()
                .contains("Start it in the sidebar")
        );
    })
    .unwrap();

    let info = revry_core::ipc::StatusInfo {
        buffering: true,
        paused: false,
        halted: false,
        buffer_seconds: 60,
        retained_seconds: 0,
        drops: 0,
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| app.on_daemon(DaemonState::Running(info), cx));
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_ne!(window.find("shrink").disabled(), Some(true));
        window.press("ctrl-shift-s", cx);
        window.render_frame(cx);
        assert!(window.find("shrink-content").visible());
        assert!(window.try_find(("shrink-preset", 25usize)).is_some());
        // The socket has no daemon behind it: the job fails and says so.
        window.click(("shrink-preset", 10usize), cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the shrink error", |app, cx| {
        let stage = app.stage().read(cx);
        !stage.shrink_open() && stage.save_block() == Some(SaveBlock::NoChange)
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shrink-content").is_none());
        assert!(window.find("snack-text").visible());
    })
    .unwrap();
}
