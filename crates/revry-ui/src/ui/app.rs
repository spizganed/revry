//! The window content: sidebar (library, status footer) and stage.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::DropdownMenu;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Animation, AnimationExt, AppContext, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, Render, ScrollStrategy,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Task, UniformListScrollHandle,
    Window, div, img, uniform_list,
};
use revry_core::ipc::Request;

use super::stage::{EmptyHint, Stage, StageClip, StageEvent};
use super::widgets::{dot, message};
use super::*;
use crate::daemon::{self, DaemonState, FooterAction, Tone};
use crate::library::{self, Clip, ScanError, detail_line};
use crate::prefs::Prefs;
use crate::thumbs::{self, ClipMeta};
use crate::tokens::{
    DAEMON_START_TIMEOUT, Look, Motion, STATUS_POLL, ThemeName, TypePreset, size, space, text,
};

/// Library load state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Library {
    Loading,
    Ready,
    /// The folder does not exist yet.
    Missing,
    Failed(String),
}

pub struct RevryApp {
    opts: AppOptions,
    prefs: Prefs,
    focus: FocusHandle,
    library: Library,
    clips: Vec<Clip>,
    meta: HashMap<PathBuf, ClipMeta>,
    requested: HashSet<PathBuf>,
    selected: Option<PathBuf>,
    list_scroll: UniformListScrollHandle,
    stage: Entity<Stage>,
    daemon: DaemonState,
    start_at: Option<Instant>,
    dir_stamp: Option<SystemTime>,
    /// Count of sidebar toggles: the animation key.
    toggles: u32,
    /// Clips that wait for a thumbnail. The thumbnail tasks read it.
    thumbs: async_channel::Sender<Clip>,
    _tasks: Vec<Task<()>>,
    _stage_events: gpui_kit::Subscription,
}

impl RevryApp {
    pub fn new(opts: AppOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hint = EmptyHint::NoClips {
            hotkey: opts.hotkey.clone(),
        };
        let stage = cx.new(|_| Stage::new(hint, opts.thumbs_dir.clone(), opts.socket.clone()));
        let stage_events = cx.subscribe(&stage, |this, _, ev: &StageEvent, cx| match ev {
            StageEvent::Created { path, source } => this.on_created(path, source, cx),
        });
        let (thumbs, thumb_rx) = async_channel::unbounded::<Clip>();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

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
                        this.meta.insert(meta.path.clone(), meta);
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
                    let Ok(socket) = this.read_with(cx, |this, _| this.opts.socket.clone()) else {
                        return;
                    };
                    let state = cx
                        .background_executor()
                        .spawn(async move { daemon::poll(&socket) })
                        .await;
                    if this
                        .update(cx, |this, cx| this.on_daemon(state, cx))
                        .is_err()
                    {
                        return;
                    }
                    if this.update(cx, |this, cx| this.check_dir(cx)).is_err() {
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
            meta: HashMap::new(),
            requested: HashSet::new(),
            selected: None,
            list_scroll: UniformListScrollHandle::new(),
            stage,
            daemon: if opts.background {
                DaemonState::Unknown
            } else {
                DaemonState::NotRunning
            },
            start_at: None,
            dir_stamp: None,
            toggles: 0,
            thumbs,
            _tasks: tasks,
            _stage_events: stage_events,
            opts,
        };
        app.rescan(cx);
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

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    pub fn stage(&self) -> &Entity<Stage> {
        &self.stage
    }

    pub fn sidebar_collapsed(&self) -> bool {
        self.prefs.sidebar_collapsed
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
            self.stage
                .update(cx, |stage, cx| stage.set_daemon_running(running, cx));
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

    fn check_dir(&mut self, cx: &mut Context<Self>) {
        let stamp = std::fs::metadata(&self.opts.save_dir)
            .and_then(|m| m.modified())
            .ok();
        if stamp != self.dir_stamp {
            self.rescan(cx);
        }
    }

    /// Read the clip folder again. Selection survives by path.
    pub fn rescan(&mut self, cx: &mut Context<Self>) {
        self.dir_stamp = std::fs::metadata(&self.opts.save_dir)
            .and_then(|m| m.modified())
            .ok();
        match library::scan(&self.opts.save_dir) {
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
        if let Some(ix) = self.clips.iter().position(|c| c.path == clip.path) {
            self.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn select_offset(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.clips.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|sel| self.clips.iter().position(|c| &c.path == sel));
        let next = match current {
            None if delta > 0 => 0,
            None => self.clips.len() - 1,
            Some(ix) => ix.saturating_add_signed(delta).min(self.clips.len() - 1),
        };
        let path = self.clips[next].path.clone();
        self.open_path(&path, cx);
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
    }

    fn save_prefs(&self) {
        if let Some(path) = &self.opts.prefs_path
            && let Err(e) = self.prefs.save(path)
        {
            log::warn!("cannot save {}: {e}", path.display());
        }
    }

    fn mute(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.stage.update(cx, |s, cx| s.toggle_mute(ix, cx));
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
        let theme = self.prefs.theme;
        let preset = self.prefs.preset;
        let focus = self.focus.clone();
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
                Button::new("appearance")
                    .ghost()
                    .icon(IconName::Palette)
                    .tooltip("Appearance")
                    .dropdown_menu(move |menu, _, _| {
                        menu.action_context(focus.clone())
                            .label("Theme")
                            .menu_with_check(
                                ThemeName::OledPitch.label(),
                                theme == ThemeName::OledPitch,
                                Box::new(ThemeOledPitch),
                            )
                            .menu_with_check(
                                ThemeName::StudioCharcoal.label(),
                                theme == ThemeName::StudioCharcoal,
                                Box::new(ThemeStudioCharcoal),
                            )
                            .menu_with_check(
                                ThemeName::DaylightPaper.label(),
                                theme == ThemeName::DaylightPaper,
                                Box::new(ThemeDaylightPaper),
                            )
                            .separator()
                            .label("Type")
                            .menu_with_check(
                                TypePreset::A.label(),
                                preset == TypePreset::A,
                                Box::new(TypePresetA),
                            )
                            .menu_with_check(
                                TypePreset::B.label(),
                                preset == TypePreset::B,
                                Box::new(TypePresetB),
                            )
                    }),
            )
            .child(
                Button::new("sidebar-toggle")
                    .ghost()
                    .icon(IconName::PanelLeftClose)
                    .tooltip("Collapse sidebar (Ctrl+B)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            )
    }

    fn render_list_header(&self, look: &Look) -> impl IntoElement {
        h_flex()
            .id("library-header")
            .flex_shrink_0()
            .px(space::MD)
            .pt(space::MD)
            .pb(space::XS)
            .gap(space::SM)
            .text_size(text::DETAIL)
            .text_color(look.c(|p| p.text_muted))
            .child(div().flex_1().child("All clips"))
            .when(self.library == Library::Ready, |el| {
                el.child(
                    div()
                        .id("clip-count")
                        .font_family(look.mono_font())
                        .child(self.clips.len().to_string())
                        .test_support(),
                )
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
        range
            .filter_map(|ix| self.clips.get(ix).cloned())
            .map(|clip| {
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
                            .child(
                                v_flex()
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
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.open_path(&path, cx);
                    }))
                    .test_support()
            })
            .collect()
    }

    fn render_library(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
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
            _ => uniform_list(
                "clip-list",
                self.clips.len(),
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
            .child(self.render_list_header(look))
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
                    v_flex().flex_1().items_center().pt(space::SM).child(
                        Button::new("sidebar-toggle")
                            .ghost()
                            .icon(IconName::PanelLeftOpen)
                            .tooltip("Expand sidebar (Ctrl+B)")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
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
fn brand_mark() -> impl IntoElement {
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

impl Render for RevryApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = *Look::global(cx);
        h_flex()
            .id("revry-app")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .items_start()
            .bg(look.c(|p| p.canvas))
            .text_color(look.c(|p| p.text))
            .font_family(look.ui_font())
            .on_action(cx.listener(|this, _: &TogglePlay, _, cx| {
                this.stage.update(cx, |s, cx| s.toggle_play(cx));
            }))
            .on_action(cx.listener(|this, _: &SeekBack, _, cx| {
                this.stage
                    .update(cx, |s, cx| s.seek_by(true, SEEK_STEP, cx));
            }))
            .on_action(cx.listener(|this, _: &SeekForward, _, cx| {
                this.stage
                    .update(cx, |s, cx| s.seek_by(false, SEEK_STEP, cx));
            }))
            .on_action(cx.listener(|this, _: &SetIn, _, cx| {
                this.stage.update(cx, |s, cx| s.mark_in(cx));
            }))
            .on_action(cx.listener(|this, _: &SetOut, _, cx| {
                this.stage.update(cx, |s, cx| s.mark_out(cx));
            }))
            .on_action(cx.listener(|this, _: &SaveClip, _, cx| {
                this.stage.update(cx, |s, cx| s.save(cx));
            }))
            .on_action(cx.listener(|this, _: &OpenShrink, _, cx| {
                this.stage.update(cx, |s, cx| s.open_shrink(cx));
            }))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                this.stage.update(cx, |s, cx| s.dismiss(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleFormat, _, cx| {
                this.stage.update(cx, |s, cx| s.toggle_format(cx));
            }))
            .on_action(cx.listener(|this, _: &ShowTrimTab, _, cx| {
                this.stage.update(cx, |s, cx| s.set_tab(DeckTab::Trim, cx));
            }))
            .on_action(cx.listener(|this, _: &ShowAudioTab, _, cx| {
                this.stage.update(cx, |s, cx| s.set_tab(DeckTab::Audio, cx));
            }))
            .on_action(cx.listener(|this, _: &MuteTrack1, _, cx| this.mute(0, cx)))
            .on_action(cx.listener(|this, _: &MuteTrack2, _, cx| this.mute(1, cx)))
            .on_action(cx.listener(|this, _: &MuteTrack3, _, cx| this.mute(2, cx)))
            .on_action(cx.listener(|this, _: &MuteTrack4, _, cx| this.mute(3, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.select_offset(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_offset(1, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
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
            .child(self.render_sidebar(&look, window, cx))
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
    }
}

impl gpui_kit::Focusable for RevryApp {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}
