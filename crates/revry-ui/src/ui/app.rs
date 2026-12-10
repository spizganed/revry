//! The window content: sidebar (library, status footer) and stage.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Animation, AnimationExt, AnyElement, AppContext, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, Render, ScrollStrategy,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Task, UniformListScrollHandle,
    Window, div, img, uniform_list,
};
use revry_core::Config;
use revry_core::ipc::{DaemonInfo, Request, Response};

use super::setup::{Mode, Setup, SetupEvent, SetupOptions};
use super::stage::reveal;
use super::stage::{EmptyHint, Stage, StageClip, StageEvent};
use super::widgets::{Segment, dot, error_line, message, note, segmented};
use super::*;
use crate::daemon::{self, DaemonState, FooterAction, Tone};
use crate::library::{self, Clip, ScanError, SortKey, detail_line};
use crate::prefs::Prefs;
use crate::setup::{Category, Step};
use crate::thumbs::{self, ClipMeta};
use crate::tokens::{
    DAEMON_START_TIMEOUT, Look, Motion, STATUS_POLL, ThemeName, TypePreset, size, space, text,
};
use crate::update::{self, Release, UpdateMode, UpdateState};

/// Set by the old app after an AppImage update: the new app starts the
/// daemon of its own AppImage.
const START_DAEMON_ENV: &str = "REVRY_START_DAEMON";

/// What fills the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// The library and the stage.
    Main,
    /// The first-launch wizard.
    Wizard,
    Settings,
}

/// Library load state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Library {
    Loading,
    Ready,
    /// The folder does not exist yet.
    Missing,
    Failed(String),
}

/// A clip title that the user edits.
struct Rename {
    path: PathBuf,
    /// Why the name cannot be used. Shown under the field.
    error: Option<String>,
}

pub struct RevryApp {
    opts: AppOptions,
    prefs: Prefs,
    focus: FocusHandle,
    library: Library,
    clips: Vec<Clip>,
    /// Filtered and sorted indices into `clips`, refreshed on state changes.
    shown_cache: Vec<usize>,
    meta: HashMap<PathBuf, ClipMeta>,
    requested: HashSet<PathBuf>,
    selected: Option<PathBuf>,
    /// The search field and its text. The list shows the clips whose title
    /// has the text.
    search: Entity<InputState>,
    query: String,
    /// The title field of the clip that is being renamed.
    rename_input: Entity<InputState>,
    rename: Option<Rename>,
    list_scroll: UniformListScrollHandle,
    stage: Entity<Stage>,
    daemon: DaemonState,
    start_at: Option<Instant>,
    dir_stamp: Option<SystemTime>,
    scan_seq: u64,
    scan_task: Option<Task<()>>,
    /// Count of sidebar toggles: the animation key.
    toggles: u32,
    /// Clips that wait for a thumbnail. The thumbnail tasks read it.
    thumbs: async_channel::Sender<Clip>,
    screen: Screen,
    /// The wizard or the settings page. The settings page stays alive when
    /// the user goes back to the clips, so unsaved changes stay.
    setup: Option<Entity<Setup>>,
    /// What the daemon reported on `Info`, once it runs.
    info: Option<DaemonInfo>,
    /// The newest release and what the app does with it.
    update: UpdateState,
    /// The update banner shows the release notes.
    update_open: bool,
    update_task: Option<Task<()>>,
    _setup_events: Option<gpui_kit::Subscription>,
    _tasks: Vec<Task<()>>,
    _stage_events: gpui_kit::Subscription,
    _field_events: [gpui_kit::Subscription; 2],
    _focus_lost: gpui_kit::Subscription,
}

impl RevryApp {
    pub fn new(opts: AppOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hint = EmptyHint::NoClips {
            hotkey: opts.hotkey.clone(),
        };
        let stage = cx.new(|_| {
            Stage::new(
                hint,
                opts.thumbs_dir.clone(),
                opts.socket.clone(),
                opts.cloud.clone(),
            )
        });
        let stage_events = cx.subscribe_in(
            &stage,
            window,
            |this, _, ev: &StageEvent, window, cx| match ev {
                StageEvent::Created { path, source } => this.on_created(path, source, cx),
                StageEvent::OpenCloud => this.open_settings(Category::Cloud, window, cx),
            },
        );
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search clips (Ctrl+F)"));
        let search_events = cx.subscribe_in(
            &search,
            window,
            |this, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.query = input.read(cx).value().to_string();
                    this.refresh_shown();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.open_first_match(window, cx),
                _ => {}
            },
        );
        let rename_input = cx.new(|cx| InputState::new(window, cx));
        let rename_events = cx.subscribe_in(
            &rename_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    if let Some(r) = this.rename.as_mut()
                        && r.error.take().is_some()
                    {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_rename(matches!(ev, InputEvent::Blur), window, cx)
                }
                _ => {}
            },
        );
        let (thumbs, thumb_rx) = async_channel::unbounded::<Clip>();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // A focused control can leave the tree: a popover closes when its
        // job starts, a page closes. Keys then reach no view, so the
        // shortcuts stop. Give the focus back to the current screen.
        let focus_lost = cx.on_focus_lost(window, |this, window, cx| match this.screen {
            Screen::Main => window.focus(&this.focus, cx),
            Screen::Settings | Screen::Wizard => this.focus_setup(window, cx),
        });

        let mut tasks = Vec::new();
        // FFmpeg runs on the background executor. The results come back to
        // these tasks on the UI thread, so no other thread wakes them.
        for _ in 0..thumbs::WORKERS {
            let (jobs, dir) = (thumb_rx.clone(), opts.thumbs_dir.clone());
            tasks.push(cx.spawn(async move |this, cx| {
                while let Ok(clip) = jobs.recv().await {
                    let dir = dir.clone();
                    let meta: ClipMeta = cx
                        .background_executor()
                        .spawn(async move { thumbs::make_meta(&dir, &clip) })
                        .await;
                    let alive = this.update(cx, |this, cx| {
                        let has_duration = meta.duration.is_some();
                        this.meta.insert(meta.path.clone(), meta);
                        if has_duration {
                            this.refresh_shown();
                        }
                        this.refresh_stage_title(cx);
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }));
        }
        if opts.background {
            tasks.push(cx.spawn(async move |this, cx| {
                loop {
                    let Ok((socket, save_dir)) = this.read_with(cx, |this, _| {
                        (this.opts.socket.clone(), this.opts.save_dir.clone())
                    }) else {
                        return;
                    };
                    let (state, stamp) = cx
                        .background_executor()
                        .spawn(async move {
                            let state = daemon::poll(&socket);
                            let stamp =
                                std::fs::metadata(&save_dir).and_then(|m| m.modified()).ok();
                            (state, stamp)
                        })
                        .await;
                    if this
                        .update(cx, |this, cx| {
                            this.on_daemon(state, cx);
                            if stamp != this.dir_stamp && this.scan_task.is_none() {
                                this.rescan(cx);
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                    cx.background_executor().timer(STATUS_POLL).await;
                }
            }));
        }
        let mut app = Self {
            prefs: opts.prefs,
            focus,
            library: Library::Loading,
            clips: Vec::new(),
            shown_cache: Vec::new(),
            meta: HashMap::new(),
            requested: HashSet::new(),
            selected: None,
            search,
            query: String::new(),
            rename_input,
            rename: None,
            list_scroll: UniformListScrollHandle::new(),
            stage,
            daemon: if opts.background {
                DaemonState::Unknown
            } else {
                DaemonState::NotRunning
            },
            start_at: None,
            dir_stamp: None,
            scan_seq: 0,
            scan_task: None,
            toggles: 0,
            thumbs,
            screen: Screen::Main,
            setup: None,
            info: None,
            update: UpdateState::Idle,
            update_open: false,
            update_task: None,
            _setup_events: None,
            _tasks: tasks,
            _stage_events: stage_events,
            _field_events: [search_events, rename_events],
            _focus_lost: focus_lost,
            opts,
        };
        app.rescan(cx);
        // An AppImage update stops the old daemon and asks the new app
        // to start its own one (see `restart`).
        if std::env::var_os(START_DAEMON_ENV).is_some() {
            // SAFETY: the UI starts no thread that reads the environment yet.
            unsafe { std::env::remove_var(START_DAEMON_ENV) };
            app.run_footer_action(FooterAction::StartDaemon, cx);
        }
        if app.prefs.updates != UpdateMode::Off
            && update::due(app.prefs.last_update_check, update::unix_now())
        {
            app.check_update(false, cx);
        }
        if app.opts.first_launch {
            app.open_wizard(window, cx);
        }
        if let Some(path) = app.opts.open.clone() {
            if let Some(bench) = app.opts.bench {
                app.stage.update(cx, |stage, _| stage.start_bench(bench));
            }
            app.open_path(&path, cx);
        }
        app
    }

    pub fn clips(&self) -> &[Clip] {
        &self.clips
    }

    /// The clips of the list as the user sees them: filtered by the
    /// search and in the order of the sort.
    pub fn shown(&self) -> Vec<&Clip> {
        self.shown_cache.iter().map(|&ix| &self.clips[ix]).collect()
    }

    fn shown_ix(&self) -> &[usize] {
        &self.shown_cache
    }

    fn refresh_shown(&mut self) {
        self.shown_cache = library::arrange(&self.clips, self.prefs.sort, &self.query, |c| {
            self.meta.get(&c.path).and_then(|m| m.duration)
        });
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    pub fn stage(&self) -> &Entity<Stage> {
        &self.stage
    }

    pub fn sidebar_collapsed(&self) -> bool {
        self.prefs.sidebar_collapsed
    }

    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// The wizard or the settings page, while one exists.
    pub fn setup(&self) -> Option<&Entity<Setup>> {
        self.setup.as_ref()
    }

    pub fn prefs(&self) -> &Prefs {
        &self.prefs
    }

    pub fn update_state(&self) -> &UpdateState {
        &self.update
    }

    pub fn config(&self) -> &Config {
        &self.opts.config
    }

    fn setup_options(&self) -> SetupOptions {
        SetupOptions {
            config_path: self.opts.config_path.clone(),
            cloud: self.opts.cloud.clone(),
            daemon_program: self.opts.daemon_program.clone(),
            session: self.opts.session,
            background: self.opts.background,
            install: self.opts.install.clone(),
            updates: self.prefs.updates,
            update: self.update.clone(),
        }
    }

    fn new_setup(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let opts = self.setup_options();
        let config = self.opts.config.clone();
        let look = (self.prefs.theme, self.prefs.preset);
        let info = self.info.clone();
        let running = matches!(self.daemon, DaemonState::Running(_));
        let setup = cx.new(|cx| Setup::new(mode, config, look, opts, info, running, cx));
        self._setup_events = Some(cx.subscribe_in(
            &setup,
            window,
            |this, _, ev: &SetupEvent, window, cx| this.on_setup(ev.clone(), window, cx),
        ));
        self.setup = Some(setup);
    }

    /// Show the first-launch wizard with the current config.
    pub fn open_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_setup(Mode::Wizard(Step::Capture), window, cx);
        self.screen = Screen::Wizard;
        self.focus_setup(window, cx);
        cx.notify();
    }

    /// Show the settings page at `category`.
    pub fn open_settings(
        &mut self,
        category: Category,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.screen == Screen::Wizard {
            return;
        }
        let reuse = self
            .setup
            .as_ref()
            .is_some_and(|s| matches!(s.read(cx).mode(), Mode::Settings(_)));
        if !reuse {
            self.new_setup(Mode::Settings(category), window, cx);
        } else if let Some(setup) = &self.setup {
            setup.update(cx, |s, cx| s.set_mode(Mode::Settings(category), cx));
        }
        if category == Category::Cloud
            && let Some(setup) = &self.setup
        {
            let panel = setup.read(cx).cloud().clone();
            panel.update(cx, |p, cx| p.refresh(cx));
        }
        self.screen = Screen::Settings;
        self.focus_setup(window, cx);
        cx.notify();
    }

    fn focus_setup(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(setup) = &self.setup {
            let handle = gpui_kit::Focusable::focus_handle(setup.read(cx), cx);
            window.focus(&handle, cx);
        }
    }

    fn close_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = Screen::Main;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn on_setup(&mut self, ev: SetupEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            SetupEvent::Saved { config, finish } => {
                self.apply_config(*config, finish, cx);
                if finish {
                    self.setup = None;
                    self._setup_events = None;
                    self.close_setup(window, cx);
                }
            }
            SetupEvent::Close => self.close_setup(window, cx),
            SetupEvent::Look(theme, preset) => self.set_look(theme, preset, window, cx),
            SetupEvent::RunWizard => self.open_wizard(window, cx),
            SetupEvent::Updates(mode) => {
                self.prefs.updates = mode;
                self.save_prefs();
            }
            SetupEvent::CheckUpdate => self.check_update(true, cx),
            SetupEvent::InstallUpdate => self.install_update(None, cx),
            SetupEvent::Restart => self.restart(cx),
        }
    }

    fn set_update(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        self.update = state.clone();
        if let Some(setup) = &self.setup {
            setup.update(cx, |s, cx| s.set_update(state, cx));
        }
        cx.notify();
    }

    /// Ask GitHub for a newer release. An automatic check (`manual` false)
    /// stays silent when it fails. Both count for the 24 h limit.
    fn check_update(&mut self, manual: bool, cx: &mut Context<Self>) {
        let Some(api) = self.opts.update_api.clone() else {
            return;
        };
        if matches!(
            self.update,
            UpdateState::Checking | UpdateState::Installing(_) | UpdateState::Ready(_)
        ) {
            return;
        }
        if manual {
            self.set_update(UpdateState::Checking, cx);
        }
        self.prefs.last_update_check = update::unix_now();
        self.save_prefs();
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { update::check(&api, update::VERSION) })
                .await;
            let _ = this.update(cx, |this, cx| this.on_checked(found, manual, cx));
        }));
    }

    fn on_checked(
        &mut self,
        found: Result<Option<Release>, String>,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        match found {
            Ok(Some(release)) => {
                if self.prefs.updates == UpdateMode::Auto && self.opts.install.can_self_update() {
                    self.install_update(Some(release), cx);
                } else {
                    self.set_update(UpdateState::Available(release), cx);
                }
            }
            Ok(None) => self.set_update(UpdateState::UpToDate, cx),
            Err(e) => {
                log::warn!("update check: {e}");
                let state = if manual {
                    UpdateState::Failed(e)
                } else {
                    UpdateState::Idle
                };
                self.set_update(state, cx);
            }
        }
    }

    /// Download and install `release`, or the one that the check found.
    fn install_update(&mut self, release: Option<Release>, cx: &mut Context<Self>) {
        let release = release.or_else(|| match &self.update {
            UpdateState::Available(r) => Some(r.clone()),
            _ => None,
        });
        let Some(release) = release else {
            return;
        };
        let kind = self.opts.install.clone();
        self.set_update(UpdateState::Installing(release.clone()), cx);
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let version = release.version.clone();
            let done = cx
                .background_executor()
                .spawn(async move { update::install(&kind, &release) })
                .await;
            let _ = this.update(cx, |this, cx| match done {
                Ok(()) => this.set_update(UpdateState::Ready(version), cx),
                Err(e) => {
                    log::warn!("update install: {e}");
                    this.set_update(UpdateState::Failed(e), cx)
                }
            });
        }));
    }

    /// Start the new UI, ask a running daemon to restart (it then runs the
    /// new binary) and close this window.
    fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(program) = self.opts.install.restart_program() else {
            return;
        };
        let socket = self.opts.socket.clone();
        let daemon_up = matches!(self.daemon, DaemonState::Running(_));
        let appimage = matches!(self.opts.install, update::InstallKind::AppImage(_));
        self.update_task = Some(cx.spawn(async move |this, cx| {
            let started = cx
                .background_executor()
                .spawn(async move {
                    let mut new_app = std::process::Command::new(&program);
                    if daemon_up && appimage {
                        // The daemon runs from the mount of the old AppImage, so a
                        // Restart runs the old version again. Stop it; the new
                        // app starts the daemon of the new AppImage.
                        if let Err(e) = daemon::request(&socket, &Request::Shutdown) {
                            log::warn!("daemon shutdown: {e}");
                        }
                        // The reply comes before the daemon exits. Wait until the
                        // socket stops answering, so the new daemon can bind it.
                        let until = Instant::now() + DAEMON_START_TIMEOUT;
                        while Instant::now() < until
                            && daemon::request(&socket, &Request::Status).is_ok()
                        {
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        new_app.env(START_DAEMON_ENV, "1");
                    }
                    new_app
                        .spawn()
                        .map_err(|e| format!("Cannot start {}: {e}", program.display()))?;
                    if daemon_up
                        && !appimage
                        && let Err(e) = daemon::request(&socket, &Request::Restart)
                    {
                        log::warn!("daemon restart: {e}");
                    }
                    Ok::<(), String>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| match started {
                Ok(()) => cx.quit(),
                Err(e) => this.set_update(UpdateState::Failed(e), cx),
            });
        }));
    }

    /// Use a config that Settings or the wizard wrote. The daemon reads
    /// `config.toml` only at start, so a running daemon restarts. The
    /// wizard also starts a daemon that does not run yet.
    fn apply_config(&mut self, config: Config, finish: bool, cx: &mut Context<Self>) {
        self.opts.save_dir = config.resolved_save_dir();
        self.opts.hotkey = config.hotkey.save_clip.clone();
        self.opts.config = config;
        self.opts.config_error = None;
        self.rescan(cx);
        match &self.daemon {
            DaemonState::Running(_) => {
                self.start_at = Some(Instant::now());
                self.info = None;
                let socket = self.opts.socket.clone();
                cx.background_executor()
                    .spawn(async move {
                        if let Err(e) = daemon::request(&socket, &Request::Restart) {
                            log::warn!("daemon restart: {e}");
                        }
                    })
                    .detach();
            }
            _ if finish && self.opts.background => {
                self.run_footer_action(FooterAction::StartDaemon, cx)
            }
            _ => {}
        }
    }

    /// Ask the daemon for its facts (GPU profile, bound key).
    fn fetch_info(&mut self, cx: &mut Context<Self>) {
        let socket = self.opts.socket.clone();
        cx.spawn(async move |this, cx| {
            let reply = cx
                .background_executor()
                .spawn(async move { daemon::request(&socket, &Request::Info) })
                .await;
            if let Ok(Response::Info(info)) = reply {
                let _ = this.update(cx, |this, cx| this.set_info(Some(info), cx));
            }
        })
        .detach();
    }

    /// Set the daemon facts (the poller and tests call it).
    pub fn set_info(&mut self, info: Option<DaemonInfo>, cx: &mut Context<Self>) {
        self.info = info.clone();
        if let Some(setup) = &self.setup {
            setup.update(cx, |s, cx| s.set_info(info, cx));
        }
    }

    /// Set the daemon state (the poller and tests call it).
    pub fn on_daemon(&mut self, state: DaemonState, cx: &mut Context<Self>) {
        let state = match (state, self.start_at) {
            (DaemonState::NotRunning, Some(at)) if at.elapsed() < DAEMON_START_TIMEOUT => {
                DaemonState::Starting
            }
            (DaemonState::NotRunning, Some(_)) => {
                self.start_at = None;
                DaemonState::Failed(format!(
                    "The daemon did not start. Run {} in a terminal to see why.",
                    self.opts.daemon_program.display()
                ))
            }
            (state, _) => {
                if matches!(state, DaemonState::Running(_)) {
                    self.start_at = None;
                }
                state
            }
        };
        if self.daemon != state {
            let running = matches!(state, DaemonState::Running(_));
            let was_running = matches!(self.daemon, DaemonState::Running(_));
            self.stage
                .update(cx, |stage, cx| stage.set_daemon_running(running, cx));
            if let Some(setup) = &self.setup {
                setup.update(cx, |s, cx| s.set_daemon_running(running, cx));
            }
            if running && !was_running && self.opts.background {
                self.fetch_info(cx);
            }
            self.daemon = state;
            cx.notify();
        }
    }

    /// Save or Shrink made a new clip: show it, and select it if the stage
    /// still shows the clip it came from.
    fn on_created(&mut self, path: &Path, source: &Path, cx: &mut Context<Self>) {
        self.rescan(cx);
        let showing = self.stage.read(cx).clip().map(|c| c.path.clone());
        if showing.as_deref() == Some(source) {
            self.open_path(path, cx);
        }
    }

    /// Read the clip folder again on the background executor. Selection
    /// survives by path.
    pub fn rescan(&mut self, cx: &mut Context<Self>) {
        let dir = self.opts.save_dir.clone();
        self.scan_seq = self.scan_seq.wrapping_add(1);
        let seq = self.scan_seq;
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let (stamp, result) = cx
                .background_executor()
                .spawn(async move {
                    let stamp = std::fs::metadata(&dir).and_then(|m| m.modified()).ok();
                    let result = library::scan(&dir);
                    (stamp, result)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.scan_seq == seq {
                    this.scan_task = None;
                    this.apply_scan(stamp, result, cx);
                }
            });
        }));
    }

    fn apply_scan(
        &mut self,
        stamp: Option<SystemTime>,
        result: Result<Vec<Clip>, ScanError>,
        cx: &mut Context<Self>,
    ) {
        self.dir_stamp = stamp;
        match result {
            Ok(clips) => {
                self.library = Library::Ready;
                self.clips = clips;
            }
            Err(ScanError::Missing(_)) => {
                self.library = Library::Missing;
                self.clips.clear();
            }
            Err(e) => {
                self.library = Library::Failed(e.to_string());
                self.clips.clear();
            }
        }
        self.refresh_shown();
        // Drop facts of files that changed or left.
        let known: HashSet<&PathBuf> = self.clips.iter().map(|c| &c.path).collect();
        self.meta.retain(|p, _| known.contains(p));
        self.requested.retain(|p| known.contains(p));
        for clip in &self.clips {
            if self.requested.insert(clip.path.clone()) {
                let _ = self.thumbs.try_send(clip.clone());
            }
        }
        if let Some(sel) = &self.selected
            && !self.clips.iter().any(|c| &c.path == sel)
        {
            self.selected = None;
            self.stage.update(cx, |stage, cx| stage.close(cx));
        }
        let hint = if self.clips.is_empty() {
            EmptyHint::NoClips {
                hotkey: self.opts.hotkey.clone(),
            }
        } else {
            EmptyHint::PickClip
        };
        self.stage.update(cx, |stage, cx| stage.set_hint(hint, cx));
        cx.notify();
    }

    fn stage_clip(&self, clip: &Clip) -> StageClip {
        let duration = self.meta.get(&clip.path).and_then(|m| m.duration);
        StageClip {
            path: clip.path.clone(),
            title: clip.title.clone().into(),
            detail: detail_line(clip, duration).into(),
            bytes: clip.bytes,
        }
    }

    fn refresh_stage_title(&mut self, cx: &mut Context<Self>) {
        let Some(clip) = self
            .selected
            .as_ref()
            .and_then(|sel| self.clips.iter().find(|c| &c.path == sel))
        else {
            return;
        };
        let clip = self.stage_clip(clip);
        self.stage.update(cx, |stage, cx| {
            if stage.clip() != Some(&clip) {
                stage.open(clip, cx);
            }
        });
    }

    fn open_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let clip = self
            .clips
            .iter()
            .find(|c| c.path == path)
            .cloned()
            .unwrap_or_else(|| Clip {
                path: path.to_path_buf(),
                title: path
                    .file_stem()
                    .map(|s| library::title_for(&s.to_string_lossy()))
                    .unwrap_or_default(),
                bytes: std::fs::metadata(path).map_or(0, |m| m.len()),
                modified: SystemTime::now(),
            });
        self.selected = Some(clip.path.clone());
        let stage_clip = self.stage_clip(&clip);
        self.stage
            .update(cx, |stage, cx| stage.open(stage_clip, cx));
        let shown = self.shown();
        if let Some(ix) = shown.iter().position(|c| c.path == clip.path) {
            self.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn select_offset(&mut self, delta: isize, cx: &mut Context<Self>) {
        let shown = self.shown_ix();
        if shown.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|sel| shown.iter().position(|&ix| &self.clips[ix].path == sel));
        let next = match current {
            None if delta > 0 => 0,
            None => shown.len() - 1,
            Some(ix) => ix.saturating_add_signed(delta).min(shown.len() - 1),
        };
        let path = self.clips[shown[next]].path.clone();
        self.open_path(&path, cx);
    }

    /// Enter in the search field: open the first match and go back to the
    /// list, so the arrow keys work.
    fn open_first_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(&ix) = self.shown_ix().first() {
            let path = self.clips[ix].path.clone();
            self.open_path(&path, cx);
        }
        window.focus(&self.focus, cx);
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.screen != Screen::Main {
            return;
        }
        if self.prefs.sidebar_collapsed {
            self.toggle_sidebar(cx);
        }
        let handle = gpui_kit::Focusable::focus_handle(self.search.read(cx), cx);
        window.focus(&handle, cx);
    }

    /// Escape in the search field: clear it and go back to the list.
    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.query.clear();
        self.refresh_shown();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn set_sort(&mut self, sort: SortKey, cx: &mut Context<Self>) {
        self.prefs.sort = sort;
        self.refresh_shown();
        self.save_prefs();
        cx.notify();
    }

    /// Make the title of `path` a text field with the file stem.
    fn start_rename(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.screen != Screen::Main
            || self.prefs.sidebar_collapsed
            || self.stage.read(cx).job_source() == Some(path.as_path())
        {
            return;
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.rename = Some(Rename { path, error: None });
        self.rename_input.update(cx, |s, cx| {
            s.set_value(stem, window, cx);
            s.select_all(window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// Rename the file. A bad name keeps the field open with the reason.
    /// `blur`: the user left the field. An unchanged name then just closes
    /// it.
    fn commit_rename(&mut self, blur: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.rename.as_ref().map(|r| r.path.clone()) else {
            return;
        };
        if self.stage.read(cx).job_source() == Some(path.as_path()) {
            if blur {
                self.cancel_rename(window, cx);
            } else if let Some(r) = self.rename.as_mut() {
                r.error = Some("Wait for the current job to finish before renaming.".into());
                cx.notify();
            }
            return;
        }
        let name = self.rename_input.read(cx).value().to_string();
        let result = library::rename_target(&path, &name).and_then(|target| {
            if target != path {
                std::fs::rename(&path, &target)
                    .map_err(|e| format!("Cannot rename the file: {e}."))?;
            }
            Ok(target)
        });
        match result {
            Ok(target) => {
                self.rename = None;
                if target != path {
                    self.finish_rename(&path, target, cx);
                }
                // A blur comes from a click that already moved the focus.
                if !blur {
                    window.focus(&self.focus, cx);
                }
                cx.notify();
            }
            Err(e) => {
                if let Some(r) = self.rename.as_mut() {
                    r.error = Some(e);
                }
                cx.notify();
            }
        }
    }

    /// The file moved from `old` to `new`. Keep its facts and its place,
    /// and open it again in the stage when it was open.
    fn finish_rename(&mut self, old: &Path, new: PathBuf, cx: &mut Context<Self>) {
        if let Some(mut meta) = self.meta.remove(old) {
            meta.path = new.clone();
            self.meta.insert(new.clone(), meta);
            self.requested.remove(old);
            self.requested.insert(new.clone());
        }
        if let Some(clip) = self.clips.iter_mut().find(|c| c.path == old) {
            clip.path = new.clone();
            clip.title = new
                .file_stem()
                .map(|s| library::title_for(&s.to_string_lossy()))
                .unwrap_or_default();
        }
        self.refresh_shown();
        let was_open = self.selected.as_deref() == Some(old);
        if was_open {
            self.selected = Some(new.clone());
        }
        self.rescan(cx);
        if was_open {
            self.open_path(&new, cx);
        }
    }

    fn set_look(
        &mut self,
        theme: Option<ThemeName>,
        preset: Option<TypePreset>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prefs.theme = theme.unwrap_or(self.prefs.theme);
        self.prefs.preset = preset.unwrap_or(self.prefs.preset);
        Look::new(self.prefs.theme, self.prefs.preset).apply(Some(window), cx);
        self.save_prefs();
        cx.notify();
        self.stage.update(cx, |_, cx| cx.notify());
        let look = (self.prefs.theme, self.prefs.preset);
        if let Some(setup) = &self.setup {
            setup.update(cx, |s, cx| s.set_look(look, cx));
        }
    }

    fn save_prefs(&self) {
        if let Some(path) = &self.opts.prefs_path
            && let Err(e) = self.prefs.save(path)
        {
            log::warn!("cannot save {}: {e}", path.display());
        }
    }

    fn mute(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.on_stage(cx, |s, cx| s.toggle_mute(ix, cx));
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.prefs.sidebar_collapsed = !self.prefs.sidebar_collapsed;
        self.toggles += 1;
        self.save_prefs();
        cx.notify();
    }

    fn run_footer_action(&mut self, action: FooterAction, cx: &mut Context<Self>) {
        match action {
            FooterAction::StartDaemon => match daemon::start(&self.opts.daemon_program) {
                Ok(()) => {
                    self.start_at = Some(Instant::now());
                    self.daemon = DaemonState::Starting;
                }
                Err(e) => {
                    self.daemon = DaemonState::Failed(format!(
                        "{e}. Install revry-daemon or start it from a terminal."
                    ));
                }
            },
            FooterAction::Resume => {
                let socket = self.opts.socket.clone();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            daemon::request(&socket, &Request::Resume)
                                .map(|_| daemon::poll(&socket))
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| match result {
                        Ok(state) => this.on_daemon(state, cx),
                        Err(e) => {
                            this.on_daemon(DaemonState::Failed(format!("Resume failed: {e}")), cx)
                        }
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    fn render_header(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("sidebar-header")
            .flex_shrink_0()
            .h(size::BAR)
            .px(space::MD)
            .gap(space::SM)
            .border_b_1()
            .border_color(look.c(|p| p.border))
            .child(brand_mark())
            .child(
                div()
                    .flex_1()
                    .text_size(text::TITLE)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(look.c(|p| p.text))
                    .child("Revry"),
            )
            .child(
                Button::new("open-settings")
                    .ghost()
                    .icon(IconName::Settings)
                    .tooltip("Settings (Ctrl+,)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_settings(Category::Recording, window, cx)
                    })),
            )
            .child(
                Button::new("sidebar-toggle")
                    .ghost()
                    .icon(IconName::PanelLeftClose)
                    .tooltip("Collapse sidebar (Ctrl+B)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            )
    }

    fn render_list_header(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.shown_ix().len();
        let count = if self.query.trim().is_empty() {
            self.clips.len().to_string()
        } else {
            format!("{shown} of {}", self.clips.len())
        };
        let entity = cx.entity();
        let sort = segmented(
            "sort",
            SortKey::ALL
                .iter()
                .map(|k| Segment::new(k.label(), format!("Sort by {}: {}", k.label(), k.tooltip())))
                .collect(),
            SortKey::ALL.iter().position(|k| *k == self.prefs.sort),
            size::SORT_W,
            look,
            move |ix, _, cx| entity.update(cx, |this, cx| this.set_sort(SortKey::ALL[ix], cx)),
        );
        v_flex()
            .id("library-header")
            .flex_shrink_0()
            .px(space::MD)
            .pt(space::MD)
            .pb(space::XS)
            .gap(space::SM)
            .child(
                h_flex()
                    .gap(space::SM)
                    .text_size(text::DETAIL)
                    .text_color(look.c(|p| p.text_muted))
                    .child(div().flex_1().child("All clips"))
                    .when(self.library == Library::Ready, |el| {
                        el.child(
                            div()
                                .id("clip-count")
                                .font_family(look.mono_font())
                                .child(count)
                                .test_support(),
                        )
                    }),
            )
            .when(!self.clips.is_empty(), |el| {
                el.child(
                    div()
                        .on_action(
                            cx.listener(|this, _: &Escape, window, cx| {
                                this.clear_search(window, cx)
                            }),
                        )
                        .child(Input::new(&self.search).id("search-input").small()),
                )
                // The control keeps its own width, so its thumb lines up.
                .child(h_flex().child(sort))
            })
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<impl IntoElement + use<>> {
        let look = *Look::global(cx);
        let focused = self.focus.is_focused(window);
        let shown = self.shown_cache.clone();
        let renaming = self
            .rename
            .as_ref()
            .map(|r| (r.path.clone(), r.error.clone()));
        range
            .filter_map(|ix| shown.get(ix).map(|&c| self.clips[c].clone()))
            .map(|clip| {
                let rename_here = renaming
                    .as_ref()
                    .filter(|(p, _)| *p == clip.path)
                    .map(|(_, e)| e.clone());
                let selected = self.selected.as_ref() == Some(&clip.path);
                let meta = self.meta.get(&clip.path);
                let detail = detail_line(&clip, meta.and_then(|m| m.duration));
                let thumb = meta.map(|m| m.thumb.clone());
                let path = clip.path.clone();
                div()
                    .id(("clip", clip.id()))
                    .h(size::ROW)
                    .px(space::SM)
                    .py(space::XXS)
                    .child(
                        h_flex()
                            .size_full()
                            .px(space::SM)
                            .gap(space::MD)
                            .rounded(size::RADIUS)
                            .border_2()
                            .border_color(if selected && focused {
                                look.c(|p| p.focus)
                            } else {
                                look.c(|p| p.panel).opacity(0.0)
                            })
                            .when(selected, |el| el.bg(look.c(|p| p.selected)))
                            .when(!selected, |el| el.hover(|s| s.bg(look.c(|p| p.hover))))
                            .child(thumb_box(thumb, &look))
                            .child(match rename_here {
                                Some(error) => v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(space::XXS)
                                    .child(
                                        div()
                                            .on_action(cx.listener(
                                                |this, _: &Escape, window, cx| {
                                                    this.cancel_rename(window, cx)
                                                },
                                            ))
                                            .child(
                                                Input::new(&self.rename_input)
                                                    .id("rename-input")
                                                    .small(),
                                            ),
                                    )
                                    .child(match error {
                                        Some(e) => error_line("rename-error", e, &look)
                                            .test_support()
                                            .into_any_element(),
                                        None => div()
                                            .truncate()
                                            .font_family(look.mono_font())
                                            .text_size(text::DETAIL)
                                            .text_color(look.c(|p| p.text_muted))
                                            .child(detail)
                                            .into_any_element(),
                                    }),
                                None => v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(space::XXS)
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(text::BODY)
                                            .text_color(look.c(|p| p.text))
                                            .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                                            .child(clip.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .font_family(look.mono_font())
                                            .text_size(text::DETAIL)
                                            .text_color(look.c(|p| p.text_muted))
                                            .child(detail),
                                    ),
                            }),
                    )
                    .on_click(
                        cx.listener(move |this, ev: &gpui_kit::ClickEvent, window, cx| {
                            if this.rename.as_ref().is_some_and(|r| r.path == path) {
                                // A click in the title field is not a row click.
                                return;
                            }
                            this.commit_rename(true, window, cx);
                            window.focus(&this.focus, cx);
                            this.open_path(&path, cx);
                            if ev.click_count() >= 2 {
                                this.start_rename(path.clone(), window, cx);
                            }
                        }),
                    )
                    .test_support()
            })
            .collect()
    }

    fn render_library(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.shown_ix();
        let body = match &self.library {
            Library::Loading => div()
                .id("library-loading")
                .flex_1()
                .flex()
                .justify_center()
                .pt(space::XL)
                .child(Spinner::new().color(look.c(|p| p.text_muted)))
                .into_any_element(),
            Library::Failed(msg) => div()
                .id("library-error")
                .flex_1()
                .p(space::LG)
                .child(message(
                    "Cannot read the clip folder",
                    format!("{msg}. Check the folder permissions or set save_dir in config.toml."),
                    look,
                ))
                .into_any_element(),
            Library::Missing | Library::Ready if self.clips.is_empty() => {
                let folder = self.opts.save_dir.display().to_string();
                v_flex()
                    .id("library-empty")
                    .flex_1()
                    .p(space::LG)
                    .gap(space::XS)
                    .text_size(text::BODY)
                    .text_color(look.c(|p| p.text_muted))
                    .child(
                        div()
                            .text_color(look.c(|p| p.text))
                            .child("Your saved clips appear here."),
                    )
                    .child(div().child("Folder:"))
                    .child(
                        div()
                            .font_family(look.mono_font())
                            .text_size(text::DETAIL)
                            .child(folder),
                    )
                    .test_support()
                    .into_any_element()
            }
            Library::Ready if shown.is_empty() => v_flex()
                .id("library-no-match")
                .flex_1()
                .p(space::LG)
                .gap(space::SM)
                .items_start()
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text_muted))
                .child(div().text_color(look.c(|p| p.text)).child(format!(
                    "No clip matches \u{201c}{}\u{201d}.",
                    self.query.trim()
                )))
                .child(
                    Button::new("search-clear")
                        .small()
                        .outline()
                        .label("Clear search")
                        .on_click(cx.listener(|this, _, window, cx| this.clear_search(window, cx))),
                )
                .test_support()
                .into_any_element(),
            _ => uniform_list(
                "clip-list",
                shown.len(),
                cx.processor(|this, range, window, cx| this.render_rows(range, window, cx)),
            )
            .track_scroll(&self.list_scroll)
            .flex_1()
            .pb(space::SM)
            .into_any_element(),
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.render_list_header(look, cx))
            .child(body)
    }

    fn render_footer(&self, look: &Look, rail: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.daemon.footer();
        let mark = match view.tone {
            Tone::Live => dot(look.c(|p| p.signal)).into_any_element(),
            Tone::Busy => Spinner::new()
                .xsmall()
                .color(look.c(|p| p.text_muted))
                .into_any_element(),
            Tone::Error => dot(look.c(|p| p.danger_text)).into_any_element(),
            Tone::Quiet => dot(look.c(|p| p.text_muted)).into_any_element(),
        };
        let text_color = match view.tone {
            Tone::Live => look.c(|p| p.signal_text),
            Tone::Error => look.c(|p| p.danger_text),
            _ => look.c(|p| p.text),
        };
        let action = view.action.map(|action| {
            let button = Button::new("daemon-action")
                .small()
                .outline()
                .on_click(cx.listener(move |this, _, _, cx| this.run_footer_action(action, cx)));
            if rail {
                let icon = match action {
                    FooterAction::StartDaemon => IconName::Play,
                    FooterAction::Resume => IconName::Play,
                };
                button.icon(icon).tooltip(action.label())
            } else {
                button.label(action.label())
            }
        });
        if rail {
            return v_flex()
                .id("status-footer")
                .flex_shrink_0()
                .items_center()
                .py(space::MD)
                .gap(space::SM)
                .border_t_1()
                .border_color(look.c(|p| p.border))
                .child(
                    div()
                        .id("status-mark")
                        .size(size::TARGET)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(mark)
                        .tooltip({
                            let text: SharedString = view.text.clone().into();
                            move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(text.clone())
                                    .build(window, cx)
                            }
                        }),
                )
                .children(action)
                .into_any_element();
        }
        h_flex()
            .id("status-footer")
            .flex_shrink_0()
            .min_h(size::BAR)
            .px(space::MD)
            .py(space::SM)
            .gap(space::SM)
            .border_t_1()
            .border_color(look.c(|p| p.border))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex().gap(space::SM).child(mark).child(
                            div()
                                .id("status-text")
                                .min_w_0()
                                .truncate()
                                .text_size(text::BODY)
                                .text_color(text_color)
                                .when(view.tone == Tone::Live, |el| {
                                    el.font_family(look.mono_font())
                                })
                                .child(view.text)
                                .test_support(),
                        ),
                    )
                    .when_some(view.hint, |el, hint| {
                        el.child(
                            div()
                                .pl(space::LG)
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text_muted))
                                .child(hint),
                        )
                    }),
            )
            .children(action)
            .into_any_element()
    }

    /// A quiet note above the status footer when a release is out.
    fn render_update(&self, look: &Look, cx: &mut Context<Self>) -> Option<AnyElement> {
        let can = self.opts.install.can_self_update();
        let column = v_flex()
            .id("update-banner")
            .flex_shrink_0()
            .gap(space::XS)
            .px(space::MD)
            .py(space::SM)
            .border_t_1()
            .border_color(look.c(|p| p.border))
            .test_support();
        let line = |text: String| {
            div()
                .id("update-text")
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text))
                .child(text)
                .test_support()
        };
        let column = match &self.update {
            UpdateState::Available(release) => {
                let toggle = |id: &'static str, label: &'static str, cx: &mut Context<Self>| {
                    Button::new(id)
                        .small()
                        .ghost()
                        .label(label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.update_open = !this.update_open;
                            cx.notify();
                        }))
                };
                let mut buttons =
                    h_flex()
                        .gap(space::SM)
                        .child(toggle("update-notes-toggle", "What's new", cx));
                buttons = if can {
                    buttons.child(
                        Button::new("update-install")
                            .small()
                            .outline()
                            .label("Install")
                            .tooltip("Download, verify and install this version")
                            .on_click(cx.listener(|this, _, _, cx| this.install_update(None, cx))),
                    )
                } else {
                    buttons.child(toggle("update-how", "How to update", cx))
                };
                column
                    .child(line(format!("Revry {} is available.", release.version)))
                    .when(self.update_open, |el| {
                        el.child(
                            div()
                                .id("update-notes")
                                .max_h(size::UPDATE_NOTES_H)
                                .overflow_y_scroll()
                                .child(note(update::plain_notes(&release.notes, 600), look))
                                .test_support(),
                        )
                        .children(
                            self.opts
                                .install
                                .how_to_update()
                                .map(|how| note(how, look).id("update-how-text").test_support()),
                        )
                    })
                    .child(buttons)
            }
            UpdateState::Installing(release) => column.child(
                h_flex()
                    .gap(space::SM)
                    .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                    .child(line(format!("Installing Revry {}...", release.version))),
            ),
            UpdateState::Ready(version) => column
                .child(line(format!(
                    "Revry {version} is ready. Restart to use it."
                )))
                .child(
                    Button::new("update-restart")
                        .small()
                        .outline()
                        .label("Restart")
                        .tooltip("Close Revry and open the new version")
                        .on_click(cx.listener(|this, _, _, cx| this.restart(cx))),
                ),
            UpdateState::Failed(e) => column.child(error_line("update-error", e.clone(), look)),
            _ => return None,
        };
        Some(column.into_any_element())
    }

    fn render_sidebar(
        &self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let collapsed = self.prefs.sidebar_collapsed;
        let content = if collapsed {
            v_flex()
                .id("sidebar-rail")
                .w(size::RAIL)
                .h_full()
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .h(size::BAR)
                        .justify_center()
                        .border_b_1()
                        .border_color(look.c(|p| p.border))
                        .child(brand_mark()),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .pt(space::SM)
                        .gap(space::XS)
                        .child(
                            Button::new("sidebar-toggle")
                                .ghost()
                                .icon(IconName::PanelLeftOpen)
                                .tooltip("Expand sidebar (Ctrl+B)")
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                        )
                        .child(
                            Button::new("open-settings")
                                .ghost()
                                .icon(IconName::Settings)
                                .tooltip("Settings (Ctrl+,)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings(Category::Recording, window, cx)
                                })),
                        ),
                )
                .child(self.render_footer(look, true, cx))
                .test_support()
                .into_any_element()
        } else {
            v_flex()
                .id("sidebar-content")
                .w(size::SIDEBAR)
                .h_full()
                .child(self.render_header(look, cx))
                .child(self.render_library(look, cx))
                .children(self.render_update(look, cx))
                .child(self.render_footer(look, false, cx))
                .test_support()
                .into_any_element()
        };
        let rem = window.rem_size();
        let (from, to) = if collapsed {
            (size::SIDEBAR.to_pixels(rem), size::RAIL.to_pixels(rem))
        } else {
            (size::RAIL.to_pixels(rem), size::SIDEBAR.to_pixels(rem))
        };
        let motion = Motion::Panel.duration(cx.reduce_motion());
        div()
            .id("sidebar")
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(look.c(|p| p.panel))
            .border_r_1()
            .border_color(look.c(|p| p.border))
            .child(content)
            .map(|el| {
                if self.toggles == 0 || motion.is_zero() {
                    el.w(to).into_any_element()
                } else {
                    el.with_animation(
                        ("sidebar-width", self.toggles),
                        Animation::new(motion).with_easing(Motion::ease),
                        move |el, t| el.w(from + (to - from) * t),
                    )
                    .into_any_element()
                }
            })
    }
}

/// The app icon in the header.
pub(super) fn brand_mark() -> impl IntoElement {
    img(std::sync::Arc::new(gpui_kit::Image::from_bytes(
        gpui_kit::ImageFormat::Png,
        include_bytes!("../../../../assets/icons/hicolor/64x64.png").to_vec(),
    )))
    .flex_shrink_0()
    .size(size::BRAND)
}

/// A 16:9 thumbnail slot. The slot keeps its size while the image loads,
/// so rows do not move.
fn thumb_box(thumb: Option<Result<PathBuf, String>>, look: &Look) -> impl IntoElement {
    let slot = div()
        .flex_shrink_0()
        .w(size::THUMB_W)
        .h(size::THUMB_H)
        .rounded(size::RADIUS)
        .overflow_hidden()
        .border_1()
        .border_color(look.c(|p| p.border))
        .bg(look.c(|p| p.stage))
        .flex()
        .items_center()
        .justify_center();
    match thumb {
        Some(Ok(path)) => slot.child(
            img(path)
                .size_full()
                .object_fit(ObjectFit::Cover)
                .with_fallback({
                    let color = look.c(|p| p.text_muted);
                    move || {
                        gpui_kit::component::Icon::new(IconName::TriangleAlert)
                            .text_color(color)
                            .into_any_element()
                    }
                }),
        ),
        Some(Err(_)) => slot.child(
            gpui_kit::component::Icon::new(IconName::TriangleAlert)
                .small()
                .text_color(look.c(|p| p.text_muted)),
        ),
        None => slot.bg(look.c(|p| p.hover)),
    }
}

impl RevryApp {
    /// Run `f` on the stage only while the library screen shows, so keys
    /// do not change a clip that is hidden behind Settings.
    fn on_stage(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Stage, &mut Context<Stage>),
    ) {
        if self.screen == Screen::Main {
            self.stage.update(cx, f);
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.screen {
            Screen::Main if self.rename.is_some() => self.cancel_rename(window, cx),
            Screen::Main => self.stage.update(cx, |s, cx| s.dismiss(cx)),
            Screen::Settings => {
                let recording = self
                    .setup
                    .as_ref()
                    .is_some_and(|s| s.read(cx).is_recording_key());
                if !recording {
                    self.close_setup(window, cx);
                }
            }
            Screen::Wizard => {}
        }
    }

    fn render_main(
        &mut self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .size_full()
            .items_start()
            .child(self.render_sidebar(look, window, cx))
            .child(div().flex_1().h_full().min_w_0().child(self.stage.clone()))
            .when_some(self.opts.config_error.clone(), |el, err| {
                el.child(
                    div()
                        .id("config-error")
                        .absolute()
                        .bottom_0()
                        .right_0()
                        .m(space::LG)
                        .p(space::MD)
                        .max_w(size::MESSAGE_W)
                        .bg(look.c(|p| p.panel))
                        .border_1()
                        .border_color(look.c(|p| p.border))
                        .rounded(size::RADIUS)
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.danger_text))
                        .child(format!(
                            "{err}. Using the default settings; fix the file and restart."
                        )),
                )
            })
            .into_any_element()
    }
}

impl Render for RevryApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = *Look::global(cx);
        let body = match (&self.screen, &self.setup) {
            (Screen::Wizard | Screen::Settings, Some(setup)) => reveal(
                div().size_full().child(setup.clone()),
                ("setup-screen", self.screen as usize),
                cx,
            ),
            _ => self.render_main(&look, window, cx),
        };
        div()
            .id("revry-app")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(look.c(|p| p.canvas))
            .text_color(look.c(|p| p.text))
            .font_family(look.ui_font())
            .on_action(cx.listener(|this, _: &TogglePlay, _, cx| {
                this.on_stage(cx, |s, cx| s.toggle_play(cx));
            }))
            .on_action(cx.listener(|this, _: &SeekBack, _, cx| {
                this.on_stage(cx, |s, cx| s.seek_by(true, SEEK_STEP, cx));
            }))
            .on_action(cx.listener(|this, _: &SeekForward, _, cx| {
                this.on_stage(cx, |s, cx| s.seek_by(false, SEEK_STEP, cx));
            }))
            .on_action(cx.listener(|this, _: &SetIn, _, cx| {
                this.on_stage(cx, |s, cx| s.mark_in(cx));
            }))
            .on_action(cx.listener(|this, _: &SetOut, _, cx| {
                this.on_stage(cx, |s, cx| s.mark_out(cx));
            }))
            .on_action(cx.listener(
                |this, _: &SaveClip, _, cx| match (this.screen, &this.setup) {
                    (Screen::Settings, Some(setup)) => setup.update(cx, |s, cx| s.save(false, cx)),
                    _ => this.on_stage(cx, |s, cx| s.save(cx)),
                },
            ))
            .on_action(cx.listener(|this, _: &OpenShrink, _, cx| {
                this.on_stage(cx, |s, cx| s.open_shrink(cx));
            }))
            .on_action(cx.listener(|this, _: &OpenUpload, _, cx| {
                this.on_stage(cx, |s, cx| s.open_upload(cx));
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings(Category::Recording, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleFormat, _, cx| {
                this.on_stage(cx, |s, cx| s.toggle_format(cx));
            }))
            .on_action(cx.listener(|this, _: &ShowTrimTab, _, cx| {
                this.on_stage(cx, |s, cx| s.set_tab(DeckTab::Trim, cx));
            }))
            .on_action(cx.listener(|this, _: &ShowAudioTab, _, cx| {
                this.on_stage(cx, |s, cx| s.set_tab(DeckTab::Audio, cx));
            }))
            .on_action(cx.listener(|this, _: &MuteTrack1, _, cx| this.mute(0, cx)))
            .on_action(cx.listener(|this, _: &MuteTrack2, _, cx| this.mute(1, cx)))
            .on_action(cx.listener(|this, _: &MuteTrack3, _, cx| this.mute(2, cx)))
            .on_action(cx.listener(|this, _: &MuteTrack4, _, cx| this.mute(3, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                if this.screen == Screen::Main {
                    this.select_offset(-1, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                if this.screen == Screen::Main {
                    this.select_offset(1, cx)
                }
            }))
            .on_action(
                cx.listener(|this, _: &FocusSearch, window, cx| this.focus_search(window, cx)),
            )
            .on_action(cx.listener(|this, _: &RenameClip, window, cx| {
                if let Some(path) = this.selected.clone() {
                    this.start_rename(path, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                if this.screen == Screen::Main {
                    this.toggle_sidebar(cx)
                }
            }))
            .on_action(cx.listener(|this, _: &ThemeOledPitch, w, cx| {
                this.set_look(Some(ThemeName::OledPitch), None, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ThemeStudioCharcoal, w, cx| {
                this.set_look(Some(ThemeName::StudioCharcoal), None, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ThemeDaylightPaper, w, cx| {
                this.set_look(Some(ThemeName::DaylightPaper), None, w, cx)
            }))
            .on_action(cx.listener(|this, _: &TypePresetA, w, cx| {
                this.set_look(None, Some(TypePreset::A), w, cx)
            }))
            .on_action(cx.listener(|this, _: &TypePresetB, w, cx| {
                this.set_look(None, Some(TypePreset::B), w, cx)
            }))
            .on_action(cx.listener(|this, _: &StartDaemon, _, cx| {
                this.run_footer_action(FooterAction::StartDaemon, cx)
            }))
            .on_action(cx.listener(|this, _: &ResumeDaemon, _, cx| {
                this.run_footer_action(FooterAction::Resume, cx)
            }))
            .child(body)
    }
}

impl gpui_kit::Focusable for RevryApp {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}
