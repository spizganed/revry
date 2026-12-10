//! The first-launch wizard and the settings page. Both edit one draft of
//! `config.toml`, so one entity holds the draft, the inputs and the shared
//! sections (capture, audio, GPU, keys, cloud). `wizard.rs` and
//! `settings.rs` lay the sections out; `cloud.rs` is the provider panel.
//! The rules are pure functions in `crate::setup`.

mod cloud;
mod settings;
mod wizard;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Anchor, AnyElement, AppContext, Context, Div, Entity, EventEmitter, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, ObjectFit, ParentElement, PathPromptOptions,
    Render, SharedString, Stateful, StatefulInteractiveElement, Styled, StyledImage, Subscription,
    Task, Window, div, img,
};
use revry_core::ipc::{DaemonInfo, HotkeyBackend, HotkeyInfo};
use revry_core::{CaptureMode, Config, ContainerKind};

pub use cloud::CloudPanel;

use super::widgets::{Segment, error_line, field_row, keycap, note, segmented};
use crate::cloud::CloudPaths;
use crate::pwapps::{self, AudioApp};
use crate::running::{self, RunningApp, ScanRoots};
use crate::setup::{
    self, Category, GpuReport, Mods, Session, Step, generation_label, vendor_label,
};
use crate::tokens::{Look, PROGRESS_DELAY, SNACK_HIDE, ThemeName, TypePreset, size, space, text};
use crate::update::{InstallKind, UpdateMode, UpdateState};

/// How often the list of apps that play sound refreshes.
const APPS_POLL: Duration = Duration::from_secs(2);

/// Which layout the entity shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Wizard(Step),
    Settings(Category),
}

/// Events for `RevryApp`.
#[derive(Debug, Clone, PartialEq)]
pub enum SetupEvent {
    /// `config.toml` was written. `finish` is true when the wizard ended.
    Saved { config: Box<Config>, finish: bool },
    /// Leave the settings page.
    Close,
    /// Change the look (Appearance). `ui.toml` keeps it.
    Look(Option<ThemeName>, Option<TypePreset>),
    /// Open the wizard again (from Settings).
    RunWizard,
    /// The user chose what the app does about updates. `ui.toml` keeps it.
    Updates(UpdateMode),
    /// Check for a new release now.
    CheckUpdate,
    /// Download and install the release that was found.
    InstallUpdate,
    /// Start the new version.
    Restart,
}

/// Inputs of the setup pages. Tests build it.
#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub config_path: PathBuf,
    pub cloud: CloudPaths,
    /// `revry-daemon`, for the save sound preview (`--play-cue`).
    pub daemon_program: PathBuf,
    pub session: Session,
    /// Probe the GPU and poll PipeWire. Off in tests.
    pub background: bool,
    pub install: InstallKind,
    /// The update mode and state when the page opens. The app pushes
    /// changes after that.
    pub updates: UpdateMode,
    pub update: UpdateState,
}

#[derive(Debug, Clone, PartialEq)]
enum Gpu {
    Unknown,
    Probing,
    Ready(Box<GpuReport>),
}

#[derive(Debug, Clone, PartialEq)]
enum Apps {
    Loading,
    Ready(Vec<AudioApp>),
    Failed(String),
}

/// The apps in the "Pick a running app" list.
#[derive(Debug, Clone, PartialEq)]
enum Running {
    Loading,
    Ready(Vec<RunningApp>),
}

/// The number fields of the Advanced drawer of Recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Num {
    Quality,
    Bitrate,
    BFrames,
    Gop,
    /// Custom replay length, shown under Replay length.
    Buffer,
    /// Custom frame rate, shown under Frame rate.
    Fps,
}

impl Num {
    const ALL: [Self; 6] = [
        Self::Quality,
        Self::Bitrate,
        Self::BFrames,
        Self::Gop,
        Self::Buffer,
        Self::Fps,
    ];

    /// True for the fields in the Advanced drawer.
    fn advanced(self) -> bool {
        !matches!(self, Self::Buffer | Self::Fps)
    }

    /// Read the field text. Empty means "use the profile value".
    fn parse(self, text: &str) -> Result<Option<u32>, String> {
        if self != Self::Buffer {
            return parse_num(text, self.range());
        }
        let t = text.trim();
        if t.is_empty() {
            return Ok(None);
        }
        let (lo, hi) = self.range();
        match setup::parse_length(t) {
            Some(v) if (lo..=hi).contains(&v) => Ok(Some(v)),
            _ => Err(
                "Enter 5 s to 30 min as seconds (90) or minutes and seconds (1:30), \
                      or leave it empty."
                    .into(),
            ),
        }
    }
    fn range(self) -> (u32, u32) {
        match self {
            Self::Quality => setup::QUALITY_RANGE,
            Self::Bitrate => setup::BITRATE_RANGE,
            Self::BFrames => (0, setup::BFRAMES_MAX),
            Self::Gop => setup::GOP_RANGE,
            Self::Buffer => setup::BUFFER_RANGE,
            Self::Fps => setup::FPS_RANGE,
        }
    }

    fn get(self, c: &Config) -> Option<u32> {
        match self {
            Self::Quality => c.encode.quality,
            Self::Bitrate => c.encode.bitrate_kbps,
            Self::BFrames => c.encode.b_frames,
            Self::Gop => c.encode.keyframe_interval_sec,
            Self::Buffer => c.buffer_seconds,
            Self::Fps => c.encode.fps,
        }
    }

    fn set(self, c: &mut Config, v: Option<u32>) {
        match self {
            Self::Quality => c.encode.quality = v,
            Self::Bitrate => c.encode.bitrate_kbps = v,
            Self::BFrames => c.encode.b_frames = v,
            Self::Gop => c.encode.keyframe_interval_sec = v,
            Self::Buffer => c.buffer_seconds = v,
            Self::Fps => c.encode.fps = v,
        }
    }
}

/// Parse a number field. Empty means "use the profile value".
fn parse_num(text: &str, (lo, hi): (u32, u32)) -> Result<Option<u32>, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(None);
    }
    match t.parse::<u32>() {
        Ok(v) if (lo..=hi).contains(&v) => Ok(Some(v)),
        _ => Err(format!(
            "Enter a whole number from {lo} to {hi}, or leave it empty."
        )),
    }
}

struct NumField {
    input: Entity<InputState>,
    /// The parse error of the text. Shown after the field loses focus or
    /// on Save.
    error: Option<String>,
    shown: bool,
}

#[derive(Default)]
struct Inputs {
    app: Option<Entity<InputState>>,
    dir: Option<Entity<InputState>>,
    nums: Vec<(Num, NumField)>,
}

pub struct Setup {
    mode: Mode,
    opts: SetupOptions,
    /// The config on disk.
    saved: Config,
    draft: Config,
    look: (ThemeName, TypePreset),
    updates: UpdateMode,
    update: UpdateState,
    gpu: Gpu,
    info: Option<DaemonInfo>,
    daemon_running: bool,
    apps: Apps,
    /// The picker of running apps (Specific apps mode).
    picker_open: bool,
    running: Running,
    /// Scans `/proc` while the picker is open. Dropping it stops the scan.
    scan_task: Option<Task<()>>,
    inputs: Inputs,
    /// The user picked Custom for the replay length or the frame rate. The
    /// field stays while the value equals a preset.
    custom_buffer: bool,
    custom_fps: bool,
    /// Set when the draft changed outside the inputs (Recommended,
    /// Discard). The next render writes the draft into the inputs.
    sync_inputs: bool,
    /// Empty the app field after an Add.
    clear_app_input: bool,
    app_error: Option<&'static str>,
    recording_key: bool,
    key_error: Option<&'static str>,
    key_focus: FocusHandle,
    cue_error: Option<String>,
    save_error: Option<String>,
    /// The "Saved" note and its id, so a late timer does not hide a newer
    /// note.
    saved_note: Option<(u64, SharedString)>,
    note_seq: u64,
    advanced: [bool; Category::ALL.len()],
    /// Counter that keys the reveal of the step or category body.
    page_seq: usize,
    cloud: Entity<CloudPanel>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl EventEmitter<SetupEvent> for Setup {}

impl Setup {
    pub fn new(
        mode: Mode,
        config: Config,
        look: (ThemeName, TypePreset),
        opts: SetupOptions,
        info: Option<DaemonInfo>,
        daemon_running: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let cloud = cx.new(|cx| CloudPanel::new(opts.cloud.clone(), cx));
        let mut tasks = Vec::new();
        let gpu = match &info {
            Some(i) => Gpu::Ready(Box::new(GpuReport::from(i))),
            // The wizard runs before the daemon, so it probes by itself.
            // The settings page does not: a clip may play on the GPU.
            None if opts.background && matches!(mode, Mode::Wizard(_)) => {
                tasks.push(cx.spawn(async move |this, cx| {
                    let report = cx
                        .background_executor()
                        .spawn(async move { setup::probe_gpu() })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.gpu == Gpu::Probing {
                            this.gpu = Gpu::Ready(Box::new(report));
                            cx.notify();
                        }
                    });
                }));
                Gpu::Probing
            }
            None => Gpu::Unknown,
        };
        if opts.background {
            tasks.push(cx.spawn(async move |this, cx| {
                loop {
                    let Ok(split) = this.read_with(cx, |this, _| this.draft.audio_split) else {
                        return;
                    };
                    let apps = cx
                        .background_executor()
                        .spawn(async move { pwapps::detect(split) })
                        .await;
                    let alive = this.update(cx, |this, cx| {
                        let apps = match apps {
                            Ok(list) => Apps::Ready(list),
                            Err(e) => Apps::Failed(e),
                        };
                        if this.apps != apps {
                            this.apps = apps;
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                    cx.background_executor().timer(APPS_POLL).await;
                }
            }));
        }
        Self {
            mode,
            saved: config.clone(),
            draft: config,
            look,
            updates: opts.updates,
            update: opts.update.clone(),
            gpu,
            info,
            daemon_running,
            apps: if opts.background {
                Apps::Loading
            } else {
                Apps::Ready(Vec::new())
            },
            picker_open: false,
            running: Running::Loading,
            scan_task: None,
            inputs: Inputs::default(),
            custom_buffer: false,
            custom_fps: false,
            sync_inputs: false,
            clear_app_input: false,
            app_error: None,
            recording_key: false,
            key_error: None,
            key_focus: cx.focus_handle(),
            cue_error: None,
            save_error: None,
            saved_note: None,
            note_seq: 0,
            advanced: [false; Category::ALL.len()],
            page_seq: 0,
            cloud,
            focus: cx.focus_handle(),
            _subs: Vec::new(),
            _tasks: tasks,
            opts,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn draft(&self) -> &Config {
        &self.draft
    }

    /// True when the draft differs from the file, or a field holds text
    /// that is not a value yet. Save then shows the error.
    pub fn is_dirty(&self) -> bool {
        self.draft != self.saved || self.inputs.nums.iter().any(|(_, f)| f.error.is_some())
    }

    pub fn is_recording_key(&self) -> bool {
        self.recording_key
    }

    pub fn cloud(&self) -> &Entity<CloudPanel> {
        &self.cloud
    }

    /// Facts from the daemon (`Info`). They replace the UI probe.
    pub fn set_info(&mut self, info: Option<DaemonInfo>, cx: &mut Context<Self>) {
        if let Some(i) = &info {
            self.gpu = Gpu::Ready(Box::new(GpuReport::from(i)));
        }
        self.info = info;
        cx.notify();
    }

    /// Set the GPU facts directly (tests and screenshots).
    pub fn set_gpu(&mut self, report: GpuReport, cx: &mut Context<Self>) {
        self.gpu = Gpu::Ready(Box::new(report));
        cx.notify();
    }

    /// Set the apps that play sound (tests).
    pub fn set_apps(&mut self, apps: Vec<AudioApp>, cx: &mut Context<Self>) {
        self.apps = Apps::Ready(apps);
        cx.notify();
    }

    /// Set the running apps of the picker (tests).
    pub fn set_running(&mut self, apps: Vec<RunningApp>, cx: &mut Context<Self>) {
        self.running = Running::Ready(apps);
        cx.notify();
    }

    pub fn is_picker_open(&self) -> bool {
        self.picker_open
    }

    /// Open or close the picker. While it is open, a task scans `/proc`
    /// at once and every `APPS_POLL`.
    fn set_picker_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.picker_open == open {
            return;
        }
        self.picker_open = open;
        self.scan_task = None;
        if open {
            self.running = Running::Loading;
            self.start_scan(cx);
        }
        cx.notify();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        if !self.opts.background {
            return;
        }
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(audio) = this.read_with(cx, |this, _| match &this.apps {
                    Apps::Ready(list) => list.clone(),
                    _ => Vec::new(),
                }) else {
                    return;
                };
                let list = cx
                    .background_executor()
                    .spawn(async move { running::scan(&ScanRoots::system(), &audio) })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    let list = Running::Ready(list);
                    if this.running != list {
                        this.running = list;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
                cx.background_executor().timer(APPS_POLL).await;
            }
        }));
    }

    pub fn set_daemon_running(&mut self, running: bool, cx: &mut Context<Self>) {
        if self.daemon_running != running {
            self.daemon_running = running;
            cx.notify();
        }
    }

    pub fn set_look(&mut self, look: (ThemeName, TypePreset), cx: &mut Context<Self>) {
        self.look = look;
        cx.notify();
    }

    pub fn set_updates(&mut self, mode: UpdateMode, cx: &mut Context<Self>) {
        self.updates = mode;
        cx.notify();
    }

    pub fn set_update(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        self.update = state;
        cx.notify();
    }

    /// Show another settings category or wizard step.
    pub fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            self.page_seq += 1;
            self.recording_key = false;
            cx.notify();
        }
    }

    fn edit(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Config)) {
        f(&mut self.draft);
        self.save_error = None;
        cx.notify();
    }

    fn field_mut(&mut self, num: Num) -> Option<&mut NumField> {
        self.inputs
            .nums
            .iter_mut()
            .find(|(n, _)| *n == num)
            .map(|(_, f)| f)
    }

    /// Show the field of Custom, filled with `current`, and focus it.
    fn pick_custom(&mut self, num: Num, current: u32, window: &mut Window, cx: &mut Context<Self>) {
        match num {
            Num::Buffer => self.custom_buffer = true,
            Num::Fps => self.custom_fps = true,
            _ => {}
        }
        if let Some(field) = self.field_mut(num) {
            field.error = None;
            field.shown = false;
            let input = field.input.clone();
            input.update(cx, |s, cx| {
                s.set_value(current.to_string(), window, cx);
                s.select_all(window, cx);
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// A preset replaces the custom field: drop its error and text.
    fn leave_custom(&mut self, num: Num) {
        match num {
            Num::Buffer => self.custom_buffer = false,
            Num::Fps => self.custom_fps = false,
            _ => {}
        }
        if let Some(field) = self.field_mut(num) {
            field.error = None;
            field.shown = false;
        }
        self.sync_inputs = true;
    }

    /// The profile that the Recommended values come from.
    fn recommended(&self) -> Option<&revry_core::GpuProfile> {
        match &self.gpu {
            Gpu::Ready(r) => r.recommended.as_ref(),
            _ => None,
        }
    }

    fn reset_recommended(&mut self, category: Category, cx: &mut Context<Self>) {
        if category == Category::Appearance {
            cx.emit(SetupEvent::Look(
                Some(ThemeName::default()),
                Some(TypePreset::default()),
            ));
            return;
        }
        setup::reset_recommended(category, &mut self.draft);
        self.custom_buffer = false;
        self.custom_fps = false;
        for (_, f) in &mut self.inputs.nums {
            f.error = None;
            f.shown = false;
        }
        self.sync_inputs = true;
        self.save_error = None;
        cx.notify();
    }

    /// Make the text fields. They need a window, so the first render
    /// makes them.
    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inputs.app.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder("Process name, e.g. cs2"));
            self._subs.push(
                cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                    InputEvent::PressEnter { .. } => this.add_app(cx),
                    InputEvent::Change if this.app_error.take().is_some() => cx.notify(),
                    _ => {}
                }),
            );
            self.inputs.app = Some(input);
        }
        if self.inputs.dir.is_none() {
            let value = self.draft.save_dir.display().to_string();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("~/Videos/Revry")
                    .default_value(value)
            });
            self._subs
                .push(cx.subscribe(&input, |this, input, ev: &InputEvent, cx| {
                    if let InputEvent::Change = ev {
                        let text = input.read(cx).value().trim().to_string();
                        this.edit(cx, |c| c.save_dir = PathBuf::from(text));
                    }
                }));
            self.inputs.dir = Some(input);
        }
        if self.inputs.nums.is_empty() {
            for num in Num::ALL {
                let value = num
                    .get(&self.draft)
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
                self._subs.push(
                    cx.subscribe(&input, move |this, input, ev: &InputEvent, cx| {
                        let text = input.read(cx).value().to_string();
                        let parsed = num.parse(&text);
                        let Some((_, field)) = this.inputs.nums.iter_mut().find(|(n, _)| *n == num)
                        else {
                            return;
                        };
                        match ev {
                            InputEvent::Change => match parsed {
                                Ok(v) => {
                                    field.error = None;
                                    field.shown = false;
                                    this.edit(cx, |c| num.set(c, v));
                                }
                                Err(e) => {
                                    field.error = Some(e);
                                    cx.notify();
                                }
                            },
                            InputEvent::Blur => {
                                field.shown = field.error.is_some();
                                cx.notify();
                            }
                            _ => {}
                        }
                    }),
                );
                self.inputs.nums.push((
                    num,
                    NumField {
                        input,
                        error: None,
                        shown: false,
                    },
                ));
            }
        }
        if std::mem::take(&mut self.clear_app_input)
            && let Some(app) = &self.inputs.app
        {
            app.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if std::mem::take(&mut self.sync_inputs) {
            if let Some(dir) = &self.inputs.dir {
                let value = self.draft.save_dir.display().to_string();
                dir.update(cx, |s, cx| s.set_value(value, window, cx));
            }
            for (num, field) in &self.inputs.nums {
                let value = num
                    .get(&self.draft)
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                field
                    .input
                    .update(cx, |s, cx| s.set_value(value, window, cx));
            }
        }
    }

    fn add_app(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.inputs.app.clone() else {
            return;
        };
        let name = input.read(cx).value().to_string();
        let CaptureMode::Allowlist { apps } = &mut self.draft.capture else {
            return;
        };
        match setup::add_app(apps, &name) {
            Ok(()) => {
                self.app_error = None;
                self.clear_app_input = true;
            }
            Err(e) => self.app_error = Some(e),
        }
        self.save_error = None;
        cx.notify();
    }

    /// Add an app of the picker. The list shows it as added.
    fn pick_app(&mut self, name: &str, cx: &mut Context<Self>) {
        self.app_error = None;
        self.edit(cx, |c| {
            if let CaptureMode::Allowlist { apps } = &mut c.capture {
                let _ = setup::add_app(apps, name);
            }
        });
    }

    fn remove_app(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.edit(cx, |c| {
            if let CaptureMode::Allowlist { apps } = &mut c.capture
                && ix < apps.len()
            {
                apps.remove(ix);
            }
        });
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Use this folder".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| {
                    this.draft.save_dir = dir;
                    this.sync_inputs = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_key_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recording_key = true;
        self.key_error = None;
        window.focus(&self.key_focus, cx);
        cx.notify();
    }

    fn stop_key_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recording_key = false;
        self.key_error = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.recording_key {
            return;
        }
        cx.stop_propagation();
        let k = &ev.keystroke;
        if k.key == "escape" && !k.modifiers.modified() {
            self.stop_key_recording(window, cx);
            return;
        }
        let mods = Mods {
            ctrl: k.modifiers.control,
            alt: k.modifiers.alt,
            shift: k.modifiers.shift,
            logo: k.modifiers.platform,
        };
        match setup::hotkey_text(mods, &k.key) {
            Ok(text) => {
                self.draft.hotkey.save_clip = text;
                self.stop_key_recording(window, cx);
            }
            Err(e) => {
                self.key_error = Some(e);
                cx.notify();
            }
        }
    }

    fn play_cue(&mut self, cx: &mut Context<Self>) {
        self.cue_error = std::process::Command::new(&self.opts.daemon_program)
            .arg("--play-cue")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|mut child| {
                // Reap it off the UI thread.
                std::thread::spawn(move || child.wait());
            })
            .err()
            .map(|e| {
                format!(
                    "Cannot play the sound: {} ({e}). Install revry-daemon.",
                    self.opts.daemon_program.display()
                )
            });
        cx.notify();
    }

    /// Check every field. Returns false and shows the errors when a field
    /// is bad.
    fn validate(&mut self, cx: &mut Context<Self>) -> bool {
        let mut ok = true;
        let mut hidden = false;
        for (num, f) in &mut self.inputs.nums {
            if f.error.is_some() {
                f.shown = true;
                ok = false;
                hidden |= num.advanced();
            }
        }
        if !ok {
            if hidden {
                self.advanced[Category::Recording as usize] = true;
            }
            self.save_error = Some("A field has a bad value. Fix it, then save again.".into());
            cx.notify();
        }
        ok
    }

    /// Write the draft to `config.toml`.
    pub fn save(&mut self, finish: bool, cx: &mut Context<Self>) {
        if !self.validate(cx) {
            return;
        }
        if let Err(e) = self.draft.save(&self.opts.config_path) {
            self.save_error = Some(format!(
                "{e}. Nothing was saved. Fix the file, then save again."
            ));
            cx.notify();
            return;
        }
        self.saved = self.draft.clone();
        self.save_error = None;
        if !finish {
            let text = if self.daemon_running {
                "Saved. The daemon restarts with the new settings."
            } else {
                "Saved. The daemon uses them when it starts."
            };
            self.show_note(text, cx);
        }
        cx.emit(SetupEvent::Saved {
            config: Box::new(self.draft.clone()),
            finish,
        });
        cx.notify();
    }

    /// Drop the changes of the draft.
    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.draft = self.saved.clone();
        self.custom_buffer = false;
        self.custom_fps = false;
        for (_, f) in &mut self.inputs.nums {
            f.error = None;
            f.shown = false;
        }
        self.app_error = None;
        self.save_error = None;
        self.sync_inputs = true;
        cx.notify();
    }

    fn show_note(&mut self, text: &'static str, cx: &mut Context<Self>) {
        self.note_seq += 1;
        let id = self.note_seq;
        self.saved_note = Some((id, text.into()));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SNACK_HIDE).await;
            let _ = this.update(cx, |this, cx| {
                if this.saved_note.as_ref().is_some_and(|(n, _)| *n == id) {
                    this.saved_note = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // Shared sections. Each returns its rows; the layouts add titles.

    pub(super) fn capture_rows(
        &self,
        wizard: bool,
        look: &Look,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mode_ix = match &self.draft.capture {
            CaptureMode::Desktop { .. } => 0,
            CaptureMode::Allowlist { .. } => 1,
            CaptureMode::Manual => 2,
        };
        let mut segments = vec![
            Segment::new("Desktop", "Buffer the desktop all the time"),
            Segment::new(
                "Specific apps",
                "Buffer only while an app from the list runs",
            ),
        ];
        if !wizard {
            segments.push(Segment::new("Manual", "Buffer only after you press Resume"));
        }
        let entity = cx.entity();
        let mode = segmented(
            "capture-mode",
            segments,
            Some(mode_ix),
            size::PROVIDER_W,
            look,
            move |ix, _, cx| {
                entity.update(cx, |this, cx| {
                    this.edit(cx, |c| {
                        c.capture = match (ix, &c.capture) {
                            (0, CaptureMode::Desktop { .. })
                            | (1, CaptureMode::Allowlist { .. }) => c.capture.clone(),
                            (0, _) => CaptureMode::default(),
                            (1, _) => CaptureMode::Allowlist { apps: Vec::new() },
                            _ => CaptureMode::Manual,
                        };
                    });
                });
            },
        );
        let hint = match mode_ix {
            0 => "Clip Discord jokes and browser moments too, no game needed.",
            1 => "The encoder runs only while one of these apps runs.",
            _ => "Nothing records until you resume from the tray, the sidebar or `revry resume`.",
        };
        let mut rows = vec![field_row("Mode", Some(hint.into()), mode, look).into_any_element()];
        match &self.draft.capture {
            CaptureMode::Desktop { monitor } => {
                rows.push(self.monitor_row(monitor, look, cx).into_any_element())
            }
            CaptureMode::Allowlist { apps } => {
                rows.push(self.allowlist_row(apps, look, cx).into_any_element())
            }
            CaptureMode::Manual => {}
        }
        rows
    }

    fn monitor_row(&self, monitor: &str, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let count = cx.displays().len().max(1);
        let wayland = self.opts.session == Session::Wayland;
        let reason = wayland.then_some("On Wayland the screen share dialog picks the monitor");
        let mut segments = vec![
            Segment::new("Active", "The monitor with the focused window").disabled_because(reason),
        ];
        for n in 1..=count {
            segments
                .push(Segment::new(n.to_string(), format!("Monitor {n}")).disabled_because(reason));
        }
        let selected = if monitor == "active" {
            Some(0)
        } else {
            monitor.parse::<usize>().ok().filter(|n| *n <= count)
        };
        let entity = cx.entity();
        let picker = segmented(
            "monitor",
            segments,
            selected,
            size::SEGMENT_W,
            look,
            move |ix, _, cx| {
                let value = if ix == 0 {
                    "active".to_string()
                } else {
                    ix.to_string()
                };
                entity.update(cx, |this, cx| {
                    this.edit(cx, |c| c.capture = CaptureMode::Desktop { monitor: value })
                });
            },
        );
        let hint: SharedString = if wayland {
            "You pick the monitor in the screen share dialog when recording starts.".into()
        } else {
            "Active follows the focused window.".into()
        };
        field_row("Monitor", Some(hint), picker, look)
    }

    fn allowlist_row(
        &self,
        apps: &[String],
        look: &Look,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let picker = self.picker(look, cx);
        let chips = apps.iter().enumerate().map(|(ix, app)| {
            h_flex()
                .id(("app-chip", ix))
                .gap(space::XS)
                .pl(space::SM)
                .h(size::SEGMENT_H)
                .border_1()
                .border_color(look.c(|p| p.border))
                .rounded(size::RADIUS)
                .bg(look.c(|p| p.canvas))
                .child(
                    div()
                        .font_family(look.mono_font())
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.text))
                        .child(app.clone()),
                )
                .child(
                    Button::new(("remove-app", ix))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip(format!("Remove {app}"))
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_app(ix, cx))),
                )
                .test_support()
        });
        let editor = v_flex()
            .items_start()
            .gap(space::SM)
            .child(picker)
            .child(
                h_flex()
                    .gap(space::SM)
                    .when_some(self.inputs.app.clone(), |el, input| {
                        el.child(
                            div()
                                .w(size::FIELD_W)
                                .child(Input::new(&input).id("app-input").small()),
                        )
                    })
                    .child(
                        Button::new("add-app")
                            .small()
                            .outline()
                            .icon(IconName::Plus)
                            .label("Add")
                            .tooltip("Add the app to the list (Enter)")
                            .on_click(cx.listener(|this, _, _, cx| this.add_app(cx))),
                    ),
            )
            .when_some(self.app_error, |el, e| {
                el.child(error_line("app-error", e, look))
            })
            .map(|el| {
                if apps.is_empty() {
                    el.child(note(
                        "No apps yet. Pick a running app, or type the process name as `ps` \
                         or the task manager shows it.",
                        look,
                    ))
                } else {
                    el.child(
                        h_flex()
                            .id("app-chips")
                            .flex_wrap()
                            .gap(space::SM)
                            .children(chips),
                    )
                }
            });
        field_row(
            "Apps",
            Some("Case does not matter; .exe is ignored.".into()),
            editor,
            look,
        )
    }

    /// The "Pick a running app" button and its popover.
    fn picker(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let setup = cx.entity();
        let entity = setup.clone();
        let look = *look;
        Popover::new("running-popover")
            .anchor(Anchor::TopLeft)
            .trigger(
                Button::new("pick-app")
                    .small()
                    .outline()
                    .label("Pick a running app")
                    .dropdown_caret(true)
                    .tooltip("Choose from the games and apps that run now")
                    .selected(self.picker_open),
            )
            .open(self.picker_open)
            .on_open_change(move |open, _, cx| {
                entity.update(cx, |this, cx| this.set_picker_open(*open, cx));
            })
            .content(move |_, _, cx| {
                let this = setup.read(cx);
                let added: Vec<String> = match &this.draft.capture {
                    CaptureMode::Allowlist { apps } => {
                        apps.iter().map(|a| a.to_lowercase()).collect()
                    }
                    _ => Vec::new(),
                };
                let body: AnyElement = match &this.running {
                    Running::Loading => h_flex()
                        .id("running-loading")
                        .gap(space::SM)
                        .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                        .child(note("Looking for running apps", &look))
                        .test_support()
                        .into_any_element(),
                    Running::Ready(list) if list.is_empty() => v_flex()
                        .id("running-empty")
                        .items_start()
                        .gap(space::SM)
                        .child(note(
                            "No apps found. Start your game, then look again.",
                            &look,
                        ))
                        .child(
                            Button::new("running-refresh")
                                .small()
                                .outline()
                                .label("Refresh")
                                .on_click({
                                    let setup = setup.clone();
                                    move |_, _, cx| {
                                        setup.update(cx, |this, cx| {
                                            this.running = Running::Loading;
                                            this.start_scan(cx);
                                            cx.notify();
                                        })
                                    }
                                }),
                        )
                        .test_support()
                        .into_any_element(),
                    Running::Ready(list) => v_flex()
                        .id("running-list")
                        .max_h(size::PICKER_H)
                        .overflow_y_scroll()
                        .border_1()
                        .border_color(look.c(|p| p.border))
                        .rounded(size::RADIUS)
                        .children(list.iter().enumerate().map(|(ix, app)| {
                            let is_added = added.contains(&app.name.to_lowercase());
                            let setup = setup.clone();
                            let name = app.name.clone();
                            running_row(app, ix, is_added, &look).child(
                                Button::new(("pick-running", ix))
                                    .xsmall()
                                    .outline()
                                    .label(if is_added { "Added" } else { "Add" })
                                    .disabled(is_added)
                                    .tooltip(format!("Add {name} to the list"))
                                    .on_click(move |_, _, cx| {
                                        setup.update(cx, |this, cx| this.pick_app(&name, cx))
                                    }),
                            )
                        }))
                        .test_support()
                        .into_any_element(),
                };
                v_flex()
                    .id("running-content")
                    .w(size::POPOVER_W)
                    .gap(space::SM)
                    .child(
                        div()
                            .text_size(text::BODY)
                            .text_color(look.c(|p| p.text))
                            .child("Running apps"),
                    )
                    .child(body)
            })
    }

    pub(super) fn audio_rows(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let split = self.draft.audio_split;
        let switch = Switch::new("audio-split")
            .checked(split)
            .label(if split { "On" } else { "Off" })
            .tooltip("Split app audio into separate tracks")
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                let on = *checked;
                this.edit(cx, |c| c.audio_split = on);
            }));
        let split_row = field_row(
            "Split tracks",
            Some(
                "Game, Comms, Mic and Background each get a track, so you can mute one later."
                    .into(),
            ),
            switch,
            look,
        );
        let list: AnyElement = match &self.apps {
            Apps::Loading => h_flex()
                .id("apps-loading")
                .gap(space::SM)
                .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                .child(note("Looking for apps that play sound", look))
                .into_any_element(),
            Apps::Failed(e) => error_line("apps-error", format!("{e}."), look).into_any_element(),
            Apps::Ready(apps) if apps.is_empty() => note(
                "No app plays sound now. Start a game, a call or a video and it shows here.",
                look,
            )
            .id("apps-empty")
            .into_any_element(),
            Apps::Ready(apps) => v_flex()
                .id("apps-list")
                .border_1()
                .border_color(look.c(|p| p.border))
                .rounded(size::RADIUS)
                .children(apps.iter().enumerate().map(|(ix, app)| {
                    let route = if split { app.route.label() } else { "Game" };
                    h_flex()
                        .id(("audio-app", ix))
                        .h(size::LANE)
                        .px(space::MD)
                        .gap(space::MD)
                        .when(ix > 0, |el| {
                            el.border_t_1().border_color(look.c(|p| p.border))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(text::BODY)
                                .text_color(look.c(|p| p.text))
                                .child(app.name.clone()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text_muted))
                                .child(route),
                        )
                }))
                .test_support()
                .into_any_element(),
        };
        let playing = field_row(
            "Playing now",
            Some("Your default microphone goes to Mic.".into()),
            list,
            look,
        );
        vec![split_row.into_any_element(), playing.into_any_element()]
    }

    /// The detected GPU and the values it recommends.
    pub(super) fn gpu_panel(&self, look: &Look) -> AnyElement {
        let panel = v_flex()
            .id("gpu-panel")
            .gap(space::XS)
            .p(space::MD)
            .border_1()
            .border_color(look.c(|p| p.border))
            .rounded(size::RADIUS)
            .bg(look.c(|p| p.canvas));
        match &self.gpu {
            Gpu::Unknown => panel
                .child(note(
                    "Start the daemon to see the GPU profile. Recommended still resets the \
                     values to the GPU defaults.",
                    look,
                ))
                .into_any_element(),
            Gpu::Probing => panel
                .child(
                    h_flex()
                        .gap(space::SM)
                        .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                        .child(note("Checking the GPU encoder", look)),
                )
                .into_any_element(),
            Gpu::Ready(report) => {
                let title = match (&report.recommended, report.vendor) {
                    (Some(p), Some(v)) => format!(
                        "{} {}",
                        vendor_label(v),
                        generation_label(&p.architecture.generation)
                    ),
                    (Some(p), None) => generation_label(&p.architecture.generation),
                    (None, Some(v)) => format!("{} GPU", vendor_label(v)),
                    (None, None) => "No GPU found".into(),
                };
                panel
                    .child(
                        h_flex()
                            .gap(space::SM)
                            .child(
                                div()
                                    .id("gpu-name")
                                    .text_size(text::TITLE)
                                    .text_color(look.c(|p| p.text))
                                    .child(title)
                                    .test_support(),
                            )
                            .when_some(report.gpu.clone(), |el, pci| {
                                el.child(
                                    div()
                                        .font_family(look.mono_font())
                                        .text_size(text::DETAIL)
                                        .text_color(look.c(|p| p.text_muted))
                                        .child(pci),
                                )
                            }),
                    )
                    .when_some(report.recommended.as_ref(), |el, p| {
                        el.child(
                            div()
                                .id("gpu-summary")
                                .font_family(look.mono_font())
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text_muted))
                                .child(setup::profile_summary(p)),
                        )
                    })
                    .when_some(report.error.clone(), |el, e| {
                        el.child(error_line("gpu-error", e, look))
                    })
                    .into_any_element()
            }
        }
    }

    pub(super) fn folder_row(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let control = h_flex()
            .gap(space::SM)
            .when_some(self.inputs.dir.clone(), |el, input| {
                el.child(
                    div()
                        .w(size::FIELD_W)
                        .child(Input::new(&input).id("folder-input").small()),
                )
            })
            .child(
                Button::new("browse-folder")
                    .small()
                    .outline()
                    .icon(IconName::FolderOpen)
                    .label("Browse")
                    .tooltip("Choose the folder for your clips")
                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
            );
        field_row(
            "Clip folder",
            Some("~ means your home folder. Revry makes the folder when it saves.".into()),
            control,
            look,
        )
        .into_any_element()
    }

    pub(super) fn key_rows(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let key = &self.draft.hotkey.save_clip;
        let caps = h_flex().gap(space::XS).children(
            setup::parse_hotkey(key)
                .unwrap_or_else(|_| vec![key.clone()])
                .into_iter()
                .map(|part| keycap(part, look)),
        );
        let control: AnyElement = if self.opts.session == Session::Wayland {
            let bound = self.info.as_ref().map(|i| &i.hotkey);
            let status: SharedString = match bound {
                Some(HotkeyInfo {
                    backend: HotkeyBackend::Portal,
                    trigger: Some(t),
                    ..
                }) => format!("Your desktop binds it as {t}.").into(),
                Some(HotkeyInfo {
                    backend: HotkeyBackend::Evdev,
                    trigger: Some(t),
                    ..
                }) => format!("Revry reads it from the input devices as {t}.").into(),
                Some(_) => "No backend bound the key. Bind `revry clip` in your compositor.".into(),
                None => "The daemon asks your desktop for this key when it starts.".into(),
            };
            v_flex()
                .id("hotkey-wayland")
                .gap(space::SM)
                .child(caps)
                .child(note(status, look))
                .child(note(
                    "On Wayland your desktop owns global keys, so Revry cannot record one. \
                     Change it in the shortcut settings of your desktop (Revry, Save a Revry \
                     clip), or bind `revry clip` in Sway, Hyprland or COSMIC.",
                    look,
                ))
                .test_support()
                .into_any_element()
        } else if self.recording_key {
            v_flex()
                .gap(space::SM)
                .child(
                    h_flex()
                        .id("key-recorder")
                        .track_focus(&self.key_focus)
                        .key_context("KeyRecorder")
                        .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                            this.on_key(ev, window, cx)
                        }))
                        .w(size::FIELD_W)
                        .h(size::TARGET)
                        .px(space::MD)
                        .gap(space::SM)
                        .border_2()
                        .border_color(look.c(|p| p.focus))
                        .rounded(size::RADIUS)
                        .bg(look.c(|p| p.canvas))
                        .child(
                            div()
                                .flex_1()
                                .text_size(text::BODY)
                                .text_color(look.c(|p| p.text))
                                .child("Press the new key"),
                        )
                        .child(note("Esc cancels", look))
                        .test_support(),
                )
                .when_some(self.key_error, |el, e| {
                    el.child(error_line("key-error", e, look))
                })
                .into_any_element()
        } else {
            h_flex()
                .gap(space::MD)
                .child(caps)
                .child(
                    Button::new("change-key")
                        .small()
                        .outline()
                        .label("Change")
                        .tooltip("Record a new save key")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.start_key_recording(window, cx)),
                        ),
                )
                .into_any_element()
        };
        let key_row = field_row(
            "Save key",
            Some("Press it in a game to save the last moments.".into()),
            control,
            look,
        );
        let cue = self.draft.save_cue;
        let sound = v_flex()
            .gap(space::SM)
            .child(
                h_flex()
                    .gap(space::MD)
                    .child(
                        Switch::new("save-cue")
                            .checked(cue)
                            .label(if cue { "On" } else { "Off" })
                            .tooltip("Play a short chime when a clip is saved")
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let on = *checked;
                                this.edit(cx, |c| c.save_cue = on);
                            })),
                    )
                    .child(
                        Button::new("play-cue")
                            .small()
                            .ghost()
                            .icon(gpui_kit::component::Icon::empty().path(crate::assets::VOLUME_ON))
                            .label("Play")
                            .tooltip("Play the save sound now")
                            .on_click(cx.listener(|this, _, _, cx| this.play_cue(cx))),
                    ),
            )
            .when_some(self.cue_error.clone(), |el, e| {
                el.child(error_line("cue-error", e, look))
            });
        let sound_row = field_row(
            "Save sound",
            Some("No overlay in games: the sound tells you the clip is saved.".into()),
            sound,
            look,
        );
        vec![key_row.into_any_element(), sound_row.into_any_element()]
    }

    /// The three choices of the update mode. The wizard and About share
    /// them. Auto is off when this install cannot replace itself.
    pub(super) fn update_mode_rows(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let can = self.opts.install.can_self_update();
        let blocked = self.opts.install.how_to_update();
        let details = [
            "Download and install new releases. A restart uses them.",
            "Check once a day and show a note when a release is out.",
            "Make no request to GitHub. You can still use Check now.",
        ];
        let choices = v_flex()
            .id("update-mode")
            .gap(space::XS)
            .children(
                UpdateMode::ALL
                    .into_iter()
                    .zip(details)
                    .map(|(mode, detail)| {
                        let selected = self.updates == mode;
                        let off = mode == UpdateMode::Auto && !can;
                        let tip = if off {
                            format!(
                                "This install cannot update itself. {}",
                                blocked.unwrap_or("")
                            )
                        } else {
                            detail.to_string()
                        };
                        let detail = if off { tip.clone() } else { detail.to_string() };
                        Button::new(("update-mode", mode as usize))
                            .small()
                            .ghost()
                            .w_full()
                            .h_auto()
                            .py(space::XS)
                            .selected(selected)
                            .disabled(off)
                            .when(selected, |b| b.bg(look.c(|p| p.selected)))
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap(space::SM)
                                    .child(div().size(size::ICON).flex_shrink_0().when(
                                        selected,
                                        |el| {
                                            el.child(
                                                gpui_kit::component::Icon::new(IconName::Check)
                                                    .small()
                                                    .text_color(look.c(|p| p.text)),
                                            )
                                        },
                                    ))
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .items_start()
                                            .child(
                                                div()
                                                    .text_size(text::BODY)
                                                    .text_color(look.c(|p| p.text))
                                                    .child(mode.label()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text::DETAIL)
                                                    .text_color(look.c(|p| p.text_muted))
                                                    .child(detail),
                                            ),
                                    ),
                            )
                            .tooltip(tip)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.updates = mode;
                                cx.emit(SetupEvent::Updates(mode));
                                cx.notify();
                            }))
                    }),
            )
            .test_support();
        vec![field_row("Updates", None, choices.w_full(), look).into_any_element()]
    }

    pub(super) fn container_row(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let entity = cx.entity();
        let selected = match self.draft.container {
            ContainerKind::Mkv => 0,
            ContainerKind::Mp4 => 1,
        };
        let control = segmented(
            "container",
            vec![
                Segment::new("MKV", "Save clips as MKV: safe if the PC crashes"),
                Segment::new("MP4", "Save clips as MP4: plays everywhere"),
            ],
            Some(selected),
            size::SEGMENT_W,
            look,
            move |ix, _, cx| {
                let kind = if ix == 0 {
                    ContainerKind::Mkv
                } else {
                    ContainerKind::Mp4
                };
                entity.update(cx, |this, cx| this.edit(cx, |c| c.container = kind));
            },
        );
        field_row(
            "Format",
            Some("MKV keeps every audio track and survives a crash.".into()),
            control,
            look,
        )
        .into_any_element()
    }
}

/// A short progress line: a spinner after `PROGRESS_DELAY`, then the text.
pub(super) fn busy_line(
    id: &'static str,
    since: Instant,
    text_: impl Into<SharedString>,
    look: &Look,
) -> AnyElement {
    let late = since.elapsed() >= PROGRESS_DELAY;
    h_flex()
        .id(id)
        .gap(space::SM)
        .when(late, |el| {
            el.child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
        })
        .child(note(text_, look))
        .test_support()
        .into_any_element()
}

impl Render for Setup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        let look = *Look::global(cx);
        let page = match self.mode {
            Mode::Wizard(step) => self
                .render_wizard(step, &look, window, cx)
                .into_any_element(),
            Mode::Settings(category) => {
                self.render_settings(category, &look, cx).into_any_element()
            }
        };
        // The page holds the focus, so the window keys (Escape, Ctrl+S)
        // reach the app while no field has the focus.
        div().size_full().track_focus(&self.focus).child(page)
    }
}

impl gpui_kit::Focusable for Setup {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Letter badge shown when an app has no icon or while the icon loads.
fn letter_icon(title: &str, look: &Look) -> AnyElement {
    div()
        .size(size::TARGET)
        .flex()
        .items_center()
        .justify_center()
        .rounded(size::RADIUS)
        .bg(look.c(|p| p.hover))
        .text_size(text::BODY)
        .text_color(look.c(|p| p.text_muted))
        .child(
            title
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default(),
        )
        .into_any_element()
}

/// One row of the picker without its button: icon, title and process
/// name, and a Game tag.
fn running_row(app: &RunningApp, ix: usize, added: bool, look: &Look) -> Stateful<Div> {
    let icon: AnyElement = match &app.icon {
        Some(path) => {
            let title = app.title.clone();
            let look = *look;
            img(path.clone())
                .size(size::TARGET)
                .rounded(size::RADIUS)
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || letter_icon(&title, &look))
                .into_any_element()
        }
        None => letter_icon(&app.title, look),
    };
    h_flex()
        .id(("running-row", ix))
        .py(space::XS)
        .px(space::SM)
        .gap(space::SM)
        .when(ix > 0, |el| {
            el.border_t_1().border_color(look.c(|p| p.border))
        })
        .child(div().flex_shrink_0().child(icon))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_size(text::BODY)
                        .text_color(look.c(|p| p.text))
                        .child(app.title.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .font_family(look.mono_font())
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.text_muted))
                        .child(app.name.clone()),
                ),
        )
        .when(app.game, |el| {
            el.child(
                div()
                    .flex_shrink_0()
                    .px(space::XS)
                    .border_1()
                    .border_color(look.c(|p| p.border))
                    .rounded(size::RADIUS)
                    .text_size(text::DETAIL)
                    .text_color(look.c(|p| p.text_muted))
                    .child("Game"),
            )
        })
        .when(added, |el| el.opacity(0.6))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_fields_parse_in_range() {
        assert_eq!(parse_num("", (1, 51)), Ok(None));
        assert_eq!(parse_num(" 22 ", (1, 51)), Ok(Some(22)));
        assert!(parse_num("0", (1, 51)).is_err());
        assert!(parse_num("abc", (1, 51)).is_err());
        assert!(parse_num("60", (1, 51)).is_err());
    }

    #[test]
    fn length_field_takes_seconds_or_minutes() {
        assert_eq!(Num::Buffer.parse("1:30"), Ok(Some(90)));
        assert_eq!(Num::Buffer.parse(" 45 "), Ok(Some(45)));
        assert_eq!(Num::Buffer.parse(""), Ok(None));
        assert!(Num::Buffer.parse("2").is_err());
        assert!(Num::Buffer.parse("31:00").is_err());
        assert_eq!(Num::Buffer.parse("30:00"), Ok(Some(1800)));
        assert!(Num::Fps.parse("0").is_err());
        assert!(Num::Fps.parse("241").is_err());
        assert_eq!(Num::Fps.parse("144"), Ok(Some(144)));
    }
}
