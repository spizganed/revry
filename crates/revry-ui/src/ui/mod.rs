//! Views. `RevryApp` is the window content: the sidebar (library and status
//! footer) and the stage (player, transport, action strip and editor deck).

mod app;
mod setup;
mod stage;
mod widgets;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{
    App, AppContext, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions, size,
};
use revry_core::config::{Config, config_path};

use crate::cloud::CloudPaths;
use crate::setup::Session;

pub use app::{RevryApp, Screen};
pub use setup::{CloudPanel, Mode, Setup, SetupEvent, SetupOptions};
pub use stage::{DeckTab, PlayStats, Stage, StageEvent, UploadRemotes};

use crate::prefs::{self, Prefs};
use crate::tokens::{self, Look};
use crate::update::{self, InstallKind};

gpui_kit::actions!(
    revry,
    [
        /// Play or pause the open clip.
        TogglePlay,
        /// Seek back by `SEEK_STEP`.
        SeekBack,
        /// Seek forward by `SEEK_STEP`.
        SeekForward,
        /// Select and open the clip above.
        SelectPrev,
        /// Select and open the clip below.
        SelectNext,
        /// Collapse or expand the sidebar.
        ToggleSidebar,
        /// Focus the clip search field.
        FocusSearch,
        /// Rename the selected clip.
        RenameClip,
        ThemeOledPitch,
        ThemeStudioCharcoal,
        ThemeDaylightPaper,
        TypePresetA,
        TypePresetB,
        /// Start `revry-daemon`.
        StartDaemon,
        /// Resume the replay buffer.
        ResumeDaemon,
        /// Set the In point at the playhead.
        SetIn,
        /// Set the Out point at the playhead.
        SetOut,
        /// Save the edit as a new file.
        SaveClip,
        /// Open the Shrink popover.
        OpenShrink,
        /// Open the Upload popover.
        OpenUpload,
        /// Open the settings page.
        OpenSettings,
        /// Cancel the running save, shrink or upload, else close the popover
        /// or the message.
        Dismiss,
        /// Switch the output format between MKV and MP4.
        ToggleFormat,
        ShowTrimTab,
        ShowAudioTab,
        /// Mute or unmute audio track 1 to 4.
        MuteTrack1,
        MuteTrack2,
        MuteTrack3,
        MuteTrack4,
        Quit,
    ]
);

/// Key context of the main view.
pub const CONTEXT: &str = "RevryApp";
/// Keys without a modifier work only outside a text field.
const PLAIN: &str = "RevryApp && !Input";

/// Seek step of the arrow keys.
pub const SEEK_STEP: Duration = Duration::from_secs(5);

/// Inputs of the UI. `from_config` reads the real files; tests build it.
#[derive(Debug, Clone)]
pub struct AppOptions {
    /// `config.toml`. Settings and the wizard write it.
    pub config_path: PathBuf,
    /// The config as read at start. Defaults when the file is missing or bad.
    pub config: Config,
    /// No `config.toml` yet: show the first-launch wizard.
    pub first_launch: bool,
    pub cloud: CloudPaths,
    pub session: Session,
    pub save_dir: PathBuf,
    /// Error text if `config.toml` could not be read.
    pub config_error: Option<String>,
    /// Save-clip hotkey, for the empty library hint.
    pub hotkey: String,
    pub socket: PathBuf,
    pub daemon_program: PathBuf,
    pub thumbs_dir: PathBuf,
    /// `ui.toml`. `None` keeps preferences in memory only (tests).
    pub prefs_path: Option<PathBuf>,
    pub prefs: Prefs,
    /// Poll the daemon and the clip folder. Off in tests.
    pub background: bool,
    pub open: Option<PathBuf>,
    pub bench: Option<Duration>,
    /// How this copy was installed. It decides if the app updates itself.
    pub install: InstallKind,
    /// The release API root. `None` makes no request (tests).
    pub update_api: Option<String>,
}

impl AppOptions {
    pub fn from_config() -> Self {
        let path = config_path();
        let (config, config_error) = match Config::load(&path) {
            Ok(config) => (config, None),
            Err(e) => (Config::default(), Some(e.to_string())),
        };
        let prefs_path = prefs::path();
        Self {
            first_launch: crate::setup::is_first_launch(&path),
            config_path: path,
            cloud: CloudPaths::from_env(),
            session: Session::detect(),
            save_dir: config.resolved_save_dir(),
            config_error,
            hotkey: config.hotkey.save_clip.clone(),
            config,
            socket: revry_core::ipc::socket_path(),
            daemon_program: crate::daemon::daemon_program(),
            thumbs_dir: crate::thumbs::cache_dir(),
            prefs: Prefs::load(&prefs_path),
            prefs_path: Some(prefs_path),
            background: true,
            open: None,
            bench: None,
            install: InstallKind::detect_here(),
            update_api: Some(update::API.to_string()),
        }
    }
}

/// Register keys. The window content handles the actions.
pub fn bind_keys(cx: &mut App) {
    let ctx = Some(CONTEXT);
    let plain = Some(PLAIN);
    cx.bind_keys([
        KeyBinding::new("space", TogglePlay, plain),
        KeyBinding::new("k", TogglePlay, plain),
        KeyBinding::new("left", SeekBack, plain),
        KeyBinding::new("j", SeekBack, plain),
        KeyBinding::new("right", SeekForward, plain),
        KeyBinding::new("l", SeekForward, plain),
        KeyBinding::new("up", SelectPrev, plain),
        KeyBinding::new("down", SelectNext, plain),
        KeyBinding::new("i", SetIn, plain),
        KeyBinding::new("o", SetOut, plain),
        KeyBinding::new("f", ToggleFormat, plain),
        KeyBinding::new("f2", RenameClip, plain),
        KeyBinding::new("escape", Dismiss, plain),
        KeyBinding::new("ctrl-s", SaveClip, ctx),
        KeyBinding::new("ctrl-shift-s", OpenShrink, ctx),
        KeyBinding::new("ctrl-u", OpenUpload, ctx),
        KeyBinding::new("ctrl-,", OpenSettings, ctx),
        KeyBinding::new("ctrl-1", ShowTrimTab, ctx),
        KeyBinding::new("ctrl-2", ShowAudioTab, ctx),
        KeyBinding::new("alt-1", MuteTrack1, ctx),
        KeyBinding::new("alt-2", MuteTrack2, ctx),
        KeyBinding::new("alt-3", MuteTrack3, ctx),
        KeyBinding::new("alt-4", MuteTrack4, ctx),
        KeyBinding::new("ctrl-b", ToggleSidebar, ctx),
        KeyBinding::new("ctrl-f", FocusSearch, ctx),
        KeyBinding::new("ctrl-q", Quit, None),
    ]);
}

fn window_icon() -> Option<Arc<image::RgbaImage>> {
    let png = include_bytes!("../../../../assets/icons/hicolor/256x256.png");
    image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()
        .map(|img| Arc::new(img.to_rgba8()))
}

/// Install fonts, look and keys. Tests call it too.
pub fn init(opts: &AppOptions, cx: &mut App) {
    gpui_kit::init(cx);
    crate::fonts::register(cx);
    crate::media::init();
    Look::new(opts.prefs.theme, opts.prefs.preset).apply(None, cx);
    bind_keys(cx);
    cx.on_action(|_: &Quit, cx| cx.quit());
}

/// Window options of the main window.
pub fn window_options(cx: &App) -> WindowOptions {
    use tokens::size::*;
    let bounds = Bounds::centered(None, size(WINDOW_W, WINDOW_H), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Revry".into()),
            ..Default::default()
        }),
        app_id: Some("dev.revry.Revry".into()),
        window_min_size: Some(size(WINDOW_MIN_W, WINDOW_MIN_H)),
        icon: window_icon(),
        // GPUI caps an inactive window at about 30 fps. The stage asks for
        // frames only while a clip plays, and a clip must play at its own
        // rate when the user watches it with the focus elsewhere.
        inactive_frame_interval: None,
        ..Default::default()
    }
}

/// Run the GUI until the window closes.
pub fn run(opts: AppOptions) {
    gpui_kit::application()
        .with_assets(crate::assets::Assets)
        .run(move |cx| {
            init(&opts, cx);
            let options = window_options(cx);
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| RevryApp::new(opts, window, cx))
            })
            .detach_and_log_err(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
}
