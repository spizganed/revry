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
use revry_ui::update::{InstallKind, UpdateMode, UpdateState};
use revry_ui::{AppOptions, RevryApp};

/// The fake rclone of the `revry-cloud` tests.
fn fake_rclone() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../revry-cloud/tests/fixtures/fake-rclone.sh")
}

fn options(save_dir: &Path, cache: &Path) -> AppOptions {
    AppOptions {
        config_path: cache.join("config/revry/config.toml"),
        config: revry_core::Config {
            save_dir: save_dir.to_path_buf(),
            ..Default::default()
        },
        first_launch: false,
        cloud: revry_ui::cloud::CloudPaths {
            bin: Some(fake_rclone()),
            config: cache.join("config/revry/rclone.conf"),
            share: Default::default(),
        },
        session: revry_ui::setup::Session::X11,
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
        install: InstallKind::Other,
        update_api: None,
    }
}

async fn open(opts: AppOptions, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<RevryApp>) {
    cx.update(|cx| ui::init(&opts, cx));
    let out = cx
        .update(|cx| {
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
        .expect("open test window");
    cx.run_until_parked();
    out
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
        hotkey_hint: None,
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
    open_clip_with(options(dir, cache), cx).await
}

async fn open_clip_with(
    opts: AppOptions,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<RevryApp>) {
    let (handle, app) = open(opts, cx).await;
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
        hotkey_hint: None,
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
        assert!(window.try_find(("shrink-preset", 50usize)).is_some());
        // The socket has no daemon behind it: the job fails and says so.
        window.click(("shrink-preset", 20usize), cx);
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

fn setup_of(app: &Entity<RevryApp>, cx: &mut TestAppContext) -> Entity<revry_ui::ui::Setup> {
    cx.update(|cx| app.read(cx).setup().cloned().expect("a setup page"))
}

#[gpui_kit::test]
async fn wizard_opens_on_first_launch_and_walks_the_steps(cx: &mut TestAppContext) {
    use revry_ui::setup::Step;
    use revry_ui::ui::Mode;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut opts = options(dir.path(), cache.path());
    opts.first_launch = true;
    let config_path = opts.config_path.clone();
    let (handle, app) = open(opts, cx).await;
    cx.update(|cx| assert_eq!(app.read(cx).screen(), ui::Screen::Wizard));
    let setup = setup_of(&app, cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("wizard").visible());
        assert!(
            window.try_find("sidebar-content").is_none(),
            "no library behind it"
        );
        assert_eq!(window.find("wizard-back").disabled(), Some(true));
        // Specific apps without an app blocks Next and says why.
        window.click(("capture-mode", 1usize), cx);
        window.render_frame(cx);
        let next = window.find("wizard-next");
        assert_eq!(next.disabled(), Some(true));
        assert!(next.description().unwrap().contains("Add at least one app"));
        // Add an app: Next works again.
        window.click("app-input", cx);
        window.input("cs2", cx);
        window.press("enter", cx);
    })
    .unwrap();
    // The input sends Enter as an event: it arrives when the update ends.
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_ne!(window.find("wizard-next").disabled(), Some(true));
        assert!(window.find(("app-chip", 0usize)).visible());
    })
    .unwrap();
    for step in [Step::Audio, Step::Gpu, Step::Keys, Step::Cloud] {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("wizard-next", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(setup.read(cx).mode(), Mode::Wizard(step)));
    }
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("cloud-panel").visible());
        window.click("wizard-back", cx);
    })
    .unwrap();
    cx.update(|cx| assert_eq!(setup.read(cx).mode(), Mode::Wizard(Step::Keys)));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.find("change-key").visible(),
            "X11 has the key recorder"
        );
        window.click("wizard-next", cx);
        window.render_frame(cx);
        window.click("wizard-next", cx);
        window.render_frame(cx);
        assert!(window.find("update-mode").visible());
        // This install cannot update itself: Install automatically is off.
        assert_eq!(window.find(("update-mode", 0usize)).disabled(), Some(true));
        assert_ne!(window.find(("update-mode", 1usize)).disabled(), Some(true));
        window.click(("update-mode", 2usize), cx);
        window.render_frame(cx);
        assert!(
            window
                .find("wizard-next")
                .description()
                .unwrap()
                .contains("start")
        );
        window.click("wizard-next", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(app.read(cx).prefs().updates, UpdateMode::Off));
    cx.update(|cx| {
        assert_eq!(app.read(cx).screen(), ui::Screen::Main);
        assert!(app.read(cx).setup().is_none());
    });
    let saved = revry_core::Config::load(&config_path).unwrap();
    assert_eq!(
        saved.capture,
        revry_core::CaptureMode::Allowlist {
            apps: vec!["cs2".into()]
        }
    );
    assert!(!revry_ui::setup::is_first_launch(&config_path));
}

#[gpui_kit::test]
async fn settings_change_saves_config_and_recommended_resets(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    cx.update(|cx| cx.set_reduce_motion(true));
    let opts = options(dir.path(), cache.path());
    let config_path = opts.config_path.clone();
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    std::fs::write(
        &config_path,
        "# my clips\nsave_dir = \"/tmp/x\"\nfuture_key = 1\n",
    )
    .unwrap();
    let (handle, app) = open(opts, cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-,", cx);
        window.render_frame(cx);
        assert!(window.find("settings").visible());
        let save = window.find("settings-save");
        assert_eq!(save.disabled(), Some(true));
        assert!(save.description().unwrap().contains("Nothing changed"));
        // Recommended is disabled: the values are the defaults.
        assert_eq!(window.find("recommended").disabled(), Some(true));
        // 30 s replay length.
        window.click(("buffer", 1usize), cx);
        window.render_frame(cx);
        assert_ne!(window.find("settings-save").disabled(), Some(true));
        assert_ne!(window.find("recommended").disabled(), Some(true));
        window.click("settings-save", cx);
        window.render_frame(cx);
        assert!(window.find("settings-status").visible());
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(app.read(cx).config().buffer_seconds, Some(30)));
    let text = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        text.contains("# my clips") && text.contains("future_key = 1"),
        "{text}"
    );
    assert_eq!(
        revry_core::Config::load(&config_path)
            .unwrap()
            .buffer_seconds,
        Some(30)
    );
    let setup = setup_of(&app, cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("recommended", cx);
        window.render_frame(cx);
        // Another category, then the Advanced drawer.
        window.click(("settings-category", 3usize), cx);
        window.render_frame(cx);
        assert!(window.find("folder-input").visible());
        window.click("advanced-toggle", cx);
        window.render_frame(cx);
        assert!(window.find("evdev").visible());
        window.press("escape", cx);
    })
    .unwrap();
    cx.update(|cx| {
        assert_eq!(setup.read(cx).draft().buffer_seconds, None);
        assert!(setup.read(cx).is_dirty(), "the reset waits for Save");
        assert_eq!(app.read(cx).screen(), ui::Screen::Main);
    });
}

#[gpui_kit::test]
async fn upload_popover_lists_remotes_and_uploads(cx: &mut TestAppContext) {
    use revry_ui::ui::UploadRemotes;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    video_clip(&dir.path().join("clip.mkv"), 1);
    let (handle, app) = open_clip(dir.path(), cache.path(), cx).await;
    let stage = cx.update(|cx| app.read(cx).stage().clone());
    // Empty: no provider yet.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-u", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the remote list", |app, cx| {
        matches!(
            app.stage().read(cx).upload_remotes(),
            UploadRemotes::Ready(_)
        )
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("upload-empty").visible());
        window.press("escape", cx);
    })
    .unwrap();
    // A remote: the list shows it and an upload runs to the end.
    std::fs::write(
        cache.path().join("config/revry/rclone.conf"),
        "[revry_dropbox]\ntype = dropbox\n",
    )
    .unwrap();
    cx.update(|cx| stage.update(cx, |s, cx| s.open_upload(cx)));
    wait_for(
        cx,
        handle,
        &app,
        "the remote",
        |app, cx| matches!(app.stage().read(cx).upload_remotes(), UploadRemotes::Ready(l) if !l.is_empty()),
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("upload-remotes").visible());
        window.click(("upload-to", 0usize), cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the upload result", |app, cx| {
        app.stage().read(cx).upload_block().is_none() && !app.stage().read(cx).upload_open()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("snack-text").visible());
        // "Connect a provider" opens Settings at Cloud.
        window.press("ctrl-u", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the popover", |app, cx| {
        matches!(
            app.stage().read(cx).upload_remotes(),
            UploadRemotes::Ready(_)
        )
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("connect-provider-link", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("cloud-panel").visible());
    })
    .unwrap();
    cx.update(|cx| assert_eq!(app.read(cx).screen(), ui::Screen::Settings));
}

#[gpui_kit::test]
async fn upload_without_rclone_says_what_to_do(cx: &mut TestAppContext) {
    use revry_ui::ui::UploadRemotes;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    video_clip(&dir.path().join("clip.mkv"), 1);
    let mut opts = options(dir.path(), cache.path());
    opts.cloud.bin = Some("/nonexistent/rclone".into());
    let (handle, app) = open(opts, cx).await;
    // The opening state ends at a time the test does not control, so the
    // test checks only the state after the first frame.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("down", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the first frame", |app, cx| {
        app.stage().read(cx).is_ready()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("upload", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the error", |app, cx| {
        matches!(
            app.stage().read(cx).upload_remotes(),
            UploadRemotes::Failed(_)
        )
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("upload-error").visible());
    })
    .unwrap();
}

/// Focus the input `id`, replace its text and let the events arrive.
/// An input sends its events when the update ends, so the caller ends the
/// update closure first.
fn retype(
    window: &mut gpui_kit::Window,
    id: impl Into<gpui_kit::ElementId>,
    text: &str,
    cx: &mut App,
) {
    window.click(id, cx);
    window.press("ctrl-a", cx);
    window.input(text, cx);
}

/// Open Settings on Recording with the config file in `cache`.
async fn recording_settings(
    dir: &Path,
    cache: &Path,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<RevryApp>) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let (handle, app) = open(options(dir, cache), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-,", cx);
        window.render_frame(cx);
    })
    .unwrap();
    (handle, app)
}

#[gpui_kit::test]
async fn custom_replay_length_saves_and_rejects_out_of_range(cx: &mut TestAppContext) {
    // Num::Buffer is the field with index 4.
    let field = ("num-input", 4usize);
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let config_path = cache.path().join("config/revry/config.toml");
    let (handle, app) = recording_settings(dir.path(), cache.path(), cx).await;
    cx.update_window(handle, |_, window, cx| {
        assert!(window.try_find(field).is_none());
        // Custom is the sixth segment. It opens the field with the value.
        window.click(("buffer", 5usize), cx);
        window.render_frame(cx);
        assert!(window.find(field).visible());
        window.input("1:30", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(app.read(cx).config().buffer_seconds, Some(90)));
    // 2 s and 31 min are out of range: Save shows the error, writes nothing.
    for bad in ["2", "31:00"] {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            retype(window, field, bad, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("settings-save", cx);
            window.render_frame(cx);
            assert!(window.find(("num-error", 4usize)).visible(), "{bad}");
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(app.read(cx).config().buffer_seconds, Some(90), "{bad}"));
    }
    assert_eq!(
        revry_core::Config::load(&config_path)
            .unwrap()
            .buffer_seconds,
        Some(90)
    );
}

#[gpui_kit::test]
async fn custom_frame_rate_saves(cx: &mut TestAppContext) {
    // Num::Fps is the field with index 5.
    let field = ("num-input", 5usize);
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (handle, app) = recording_settings(dir.path(), cache.path(), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.click(("fps", 3usize), cx);
        window.render_frame(cx);
        window.input("144", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(app.read(cx).config().encode.fps, Some(144)));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        retype(window, field, "241", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-save", cx);
        window.render_frame(cx);
        assert!(window.find(("num-error", 5usize)).visible());
    })
    .unwrap();
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(app.read(cx).config().encode.fps, Some(144)));
}

/// A clip of `bytes` bytes, `age_secs` old.
fn sized_clip(dir: &Path, name: &str, bytes: usize, age_secs: u64) {
    std::fs::write(dir.join(name), vec![b'x'; bytes]).unwrap();
    clip_age(dir, name, age_secs);
}

fn clip_age(dir: &Path, name: &str, age_secs: u64) {
    let t = std::time::SystemTime::now() - Duration::from_secs(age_secs);
    std::fs::File::options()
        .write(true)
        .open(dir.join(name))
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn shown_titles(app: &Entity<RevryApp>, cx: &mut TestAppContext) -> Vec<String> {
    cx.update(|cx| {
        app.read(cx)
            .shown()
            .iter()
            .map(|c| c.title.clone())
            .collect()
    })
}

#[gpui_kit::test]
async fn sort_and_search_change_the_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    sized_clip(dir.path(), "bravo.mkv", 30, 10);
    sized_clip(dir.path(), "alpha.mkv", 10, 20);
    sized_clip(dir.path(), "Charlie.mkv", 20, 30);
    let prefs_path = cache.path().join("ui.toml");
    let mut opts = options(dir.path(), cache.path());
    opts.prefs_path = Some(prefs_path.clone());
    let (handle, app) = open(opts, cx).await;
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(shown_titles(&app, cx), ["bravo", "alpha", "Charlie"]);
    // Name (A to Z, any case), then Size (largest first).
    cx.update_window(handle, |_, window, cx| {
        window.click(("sort", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(shown_titles(&app, cx), ["alpha", "bravo", "Charlie"]);
    cx.update_window(handle, |_, window, cx| {
        window.click(("sort", 2usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(shown_titles(&app, cx), ["bravo", "Charlie", "alpha"]);
    assert_eq!(
        Prefs::load(&prefs_path).sort,
        revry_ui::library::SortKey::Size
    );
    // Search keeps the sort and ignores the case.
    cx.update_window(handle, |_, window, cx| {
        window.click("search-input", cx);
        window.input("AR", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(shown_titles(&app, cx), ["Charlie"]);
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-a", cx);
        window.input("zzz", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("library-no-match").visible());
        assert!(window.try_find("clip-list").is_none());
        // Escape clears the search.
        window.press("escape", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("library-no-match").is_none());
    })
    .unwrap();
    assert_eq!(shown_titles(&app, cx), ["bravo", "Charlie", "alpha"]);
    // Down walks the sorted list.
    cx.update_window(handle, |_, window, cx| {
        window.press("down", cx);
        window.press("down", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected(), Some(app.shown()[1].path.as_path()));
    });
}

#[gpui_kit::test]
async fn f2_renames_the_clip_on_disk(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    sized_clip(dir.path(), "alpha.mkv", 10, 10);
    sized_clip(dir.path(), "bravo.mkv", 20, 20);
    let (handle, app) = open(options(dir.path(), cache.path()), cx).await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("down", cx);
        window.press("f2", cx);
        window.render_frame(cx);
        assert!(window.find("rename-input").visible());
        // The field holds the stem, selected: typing replaces it.
        window.input("boss fight", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let new = dir.path().join("boss fight.mkv");
    assert!(new.exists() && !dir.path().join("alpha.mkv").exists());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("rename-input").is_none());
    })
    .unwrap();
    assert_eq!(shown_titles(&app, cx), ["boss fight", "bravo"]);
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected(), Some(new.as_path()));
        let stage = app.stage().read(cx);
        assert_eq!(stage.clip().map(|c| c.path.as_path()), Some(new.as_path()));
    });
    // A name that exists stays on screen with the reason.
    cx.update_window(handle, |_, window, cx| {
        window.press("f2", cx);
        window.render_frame(cx);
        window.press("ctrl-a", cx);
        window.input("bravo", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("rename-error").visible());
        assert!(window.find("rename-input").visible());
        // Escape cancels.
        window.press("escape", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("rename-input").is_none());
    })
    .unwrap();
    assert!(new.exists() && dir.path().join("bravo.mkv").exists());
    assert_eq!(shown_titles(&app, cx), ["boss fight", "bravo"]);
}

/// A one-shot fake link host on 127.0.0.1. It takes one request, answers
/// `reply` and returns the request bytes.
fn fake_host(status: u16, reply: &'static str) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api.php", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = conn.read(&mut buf).unwrap();
            req.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&req).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text
                    .to_lowercase()
                    .split("content-length: ")
                    .nth(1)
                    .and_then(|r| r.split("\r\n").next()?.parse::<usize>().ok())
                    .unwrap_or(0);
                if req.len() >= end + 4 + len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        let _ = write!(
            conn,
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        req
    });
    (url, handle)
}

#[gpui_kit::test]
async fn share_section_uploads_to_a_host_and_copies_the_link(cx: &mut TestAppContext) {
    use revry_cloud::Expiry;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    video_clip(&dir.path().join("clip.mkv"), 1);
    let (url, server) = fake_host(200, "https://litter.catbox.moe/fake1.mkv\n");
    let mut opts = options(dir.path(), cache.path());
    opts.cloud.share.litterbox = url;
    let (handle, app) = open_clip_with(opts, cx).await;
    let stage = cx.update(|cx| app.read(cx).stage().clone());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-u", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the popover", |app, cx| {
        app.stage().read(cx).upload_open()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("share-section").visible());
        assert!(window.find("share-litterbox").visible());
        assert!(window.find("share-catbox").visible());
        // 24 h is the default; 72 h is the fourth choice.
        assert_eq!(stage.read(cx).share_expiry(), Expiry::Hours24);
        window.click(("share-time", 3usize), cx);
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(stage.read(cx).share_expiry(), Expiry::Hours72);
        window.click("share-litterbox", cx);
    })
    .unwrap();
    wait_for(cx, handle, &app, "the share result", |app, cx| {
        app.stage().read(cx).upload_block().is_none() && !app.stage().read(cx).upload_open()
    });
    let link = cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(link.as_deref(), Some("https://litter.catbox.moe/fake1.mkv"));
    let req = String::from_utf8_lossy(&server.join().unwrap()).to_string();
    assert!(req.contains("name=\"time\"\r\n\r\n72h"));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("snack-text").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn running_app_picker_adds_an_app_to_the_allowlist(cx: &mut TestAppContext) {
    use revry_ui::running::RunningApp;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut opts = options(dir.path(), cache.path());
    opts.first_launch = true;
    let (handle, app) = open(opts, cx).await;
    let setup = setup_of(&app, cx);
    let fake = |name: &str, title: &str, game: bool| RunningApp {
        name: name.into(),
        title: title.into(),
        icon: None,
        game,
        sound: false,
    };
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("capture-mode", 1usize), cx);
        window.render_frame(cx);
        window.click("pick-app", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("running-loading").visible());
        setup.update(cx, |s, cx| {
            s.set_running(vec![], cx);
        });
        window.render_frame(cx);
        assert!(window.find("running-empty").visible());
        setup.update(cx, |s, cx| {
            s.set_running(
                vec![
                    fake("cs2", "Counter-Strike 2", true),
                    fake("firefox", "Firefox", false),
                ],
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.find("running-list").visible());
        window.click(("pick-running", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(window.find(("pick-running", 0usize)).disabled(), Some(true));
        assert_ne!(window.find(("pick-running", 1usize)).disabled(), Some(true));
    })
    .unwrap();
    cx.update(|cx| {
        assert_eq!(
            setup.read(cx).draft().capture,
            revry_core::CaptureMode::Allowlist {
                apps: vec!["cs2".into()]
            }
        );
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("app-chip", 0usize)).visible());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn about_shows_the_version_and_the_links(cx: &mut TestAppContext) {
    use revry_ui::setup::Category;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (handle, _app) = recording_settings(dir.path(), cache.path(), cx).await;
    let about = Category::ALL
        .iter()
        .position(|c| *c == Category::About)
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.click(("settings-category", about), cx);
        window.render_frame(cx);
        assert!(window.find("about-version").visible());
        // GitHub, Releases, Report a bug, Ko-fi.
        for ix in 0..4usize {
            assert!(window.find(("about-link", ix)).visible(), "link {ix}");
        }
        assert!(window.find("check-update").visible());
        assert!(window.find("update-mode").visible());
        // No release API in this test: Check now does nothing.
        window.click("check-update", cx);
        window.render_frame(cx);
        assert!(window.find("update-status").visible());
    })
    .unwrap();
}

fn sha_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A fake GitHub on 127.0.0.1 with release 9.9.9 whose AppImage is `image`.
fn fake_github(image: &[u8]) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let release = format!(
        r#"{{"tag_name":"v9.9.9","prerelease":false,"draft":false,"body":"New\n- a faster thing","html_url":"{base}/page","assets":[
{{"name":"Revry-9.9.9-x86_64.AppImage","browser_download_url":"{base}/app"}},
{{"name":"SHA256SUMS","browser_download_url":"{base}/sums"}}]}}"#
    );
    let sums = format!("{}  Revry-9.9.9-x86_64.AppImage\n", sha_hex(image));
    let routes = [
        ("/releases/latest", release.into_bytes()),
        ("/app", image.to_vec()),
        ("/sums", sums.into_bytes()),
    ];
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                header.clear();
            }
            let hit = routes.iter().find(|(p, _)| *p == path);
            let (status, body) = match hit {
                Some((_, b)) => ("200 OK", b.as_slice()),
                None => ("404 Not Found", &b""[..]),
            };
            let _ = write!(
                conn,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(body);
        }
    });
    base
}

#[gpui_kit::test]
async fn a_new_release_shows_a_note_that_explains_how_to_update(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let mut opts = options(dir.path(), cache.path());
    opts.update_api = Some(fake_github(b"new image"));
    let (handle, app) = open(opts, cx).await;
    wait_for(
        cx,
        handle,
        &app,
        "the release",
        |app, _| matches!(app.update_state(), UpdateState::Available(r) if r.version == "9.9.9"),
    );
    cx.update(|cx| assert!(app.read(cx).prefs().last_update_check > 0));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("update-banner").visible());
        // A package install cannot install: it shows How to update.
        assert!(window.try_find("update-install").is_none());
        window.click("update-how", cx);
        window.render_frame(cx);
        assert!(window.find("update-notes").visible());
        assert!(window.find("update-how-text").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
async fn an_appimage_installs_the_release_and_offers_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let target = cache.path().join("Revry.AppImage");
    std::fs::write(&target, "old image").unwrap();
    let mut opts = options(dir.path(), cache.path());
    opts.install = InstallKind::AppImage(target.clone());
    opts.update_api = Some(fake_github(b"new image"));
    let (handle, app) = open(opts, cx).await;
    wait_for(cx, handle, &app, "the release", |app, _| {
        matches!(app.update_state(), UpdateState::Available(_))
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("update-install").visible());
        window.click("update-install", cx);
    })
    .unwrap();
    wait_for(
        cx,
        handle,
        &app,
        "the install",
        |app, _| matches!(app.update_state(), UpdateState::Ready(v) if v == "9.9.9"),
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("update-restart").visible());
    })
    .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"new image");
}

#[gpui_kit::test]
async fn auto_mode_installs_without_a_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let target = cache.path().join("Revry.AppImage");
    std::fs::write(&target, "old image").unwrap();
    let mut opts = options(dir.path(), cache.path());
    opts.install = InstallKind::AppImage(target.clone());
    opts.prefs.updates = UpdateMode::Auto;
    opts.update_api = Some(fake_github(b"new image"));
    let (handle, app) = open(opts, cx).await;
    wait_for(cx, handle, &app, "the install", |app, _| {
        matches!(app.update_state(), UpdateState::Ready(_))
    });
    assert_eq!(std::fs::read(&target).unwrap(), b"new image");
}

#[gpui_kit::test]
async fn off_mode_makes_no_request(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let mut opts = options(dir.path(), cache.path());
    opts.prefs.updates = UpdateMode::Off;
    opts.update_api = Some(fake_github(b"new image"));
    let (_handle, app) = open(opts, cx).await;
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(*app.read(cx).update_state(), UpdateState::Idle);
        assert_eq!(app.read(cx).prefs().last_update_check, 0);
    });
}

#[gpui_kit::test]
async fn window_options_uses_desktop_app_id(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let opts = ui::window_options(cx);
        assert_eq!(opts.app_id.as_deref(), Some("dev.revry.Revry"));
    });
}

#[gpui_kit::test]
async fn sftp_form_shows_key_file_field_only_for_sftp(cx: &mut TestAppContext) {
    use revry_ui::setup::Category;
    let dir = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (handle, app) = open(options(dir.path(), cache.path()), cx).await;
    cx.update_window(handle, |_, window, cx| {
        app.update(cx, |a, cx| a.open_settings(Category::Cloud, window, cx));
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("cloud-panel").visible());
        assert!(window.try_find("sftp-key-file").is_none());
        window.click(("provider-nas", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("sftp-key-file").visible());
        window.click(("provider-nas", 1usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sftp-key-file").is_none());
    })
    .unwrap();
}
