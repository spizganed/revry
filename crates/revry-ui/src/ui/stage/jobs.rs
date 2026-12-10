//! Save and Shrink: the jobs, the action strip at the top right of the
//! stage, the Shrink popover and the message (snackbar) under the deck.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState, NumberInput};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Anchor, AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};
use revry_core::ipc::Response;

use super::{Load, Stage, StageEvent, reveal};
use crate::daemon::{self, ShrinkCancel};
use crate::edit::{self, SHRINK_MAX_MB, SHRINK_MIN_MB, SHRINK_PRESETS};
use crate::library::format_size;
use crate::tokens::{Look, PROGRESS_DELAY, PROGRESS_TICK, SNACK_HIDE, size, space, text};

/// The running Save or Shrink. Only one runs at a time.
pub(super) struct Job {
    pub(super) source: PathBuf,
    pub(super) since: Instant,
    pub(super) kind: JobKind,
    pub(super) _task: gpui_kit::Task<()>,
}

pub(super) enum JobKind {
    Save {
        /// 0.0 to 1.0, as `f32` bits: the export writes it, render reads it.
        progress: Arc<AtomicU32>,
        cancel: Arc<AtomicBool>,
    },
    Shrink {
        target_mb: u32,
        cancel: ShrinkCancel,
    },
    Upload {
        /// The provider name, for the status text.
        label: String,
        /// 0.0 to 1.0, as `f32` bits: the upload writes it, render reads it.
        progress: Arc<AtomicU32>,
        cancel: Arc<AtomicBool>,
    },
}

impl Job {
    pub(super) fn cancel(&self) {
        match &self.kind {
            JobKind::Save { cancel, .. } | JobKind::Upload { cancel, .. } => {
                cancel.store(true, Ordering::Relaxed)
            }
            JobKind::Shrink { cancel, .. } => cancel.cancel(),
        }
    }
}

/// A short message under the deck. An error stays until closed.
pub(super) struct Snack {
    id: u64,
    error: bool,
    text: SharedString,
}

/// How the export ends.
enum SaveMsg {
    Done,
    Cancelled,
    Failed { errno: Option<i32>, detail: String },
}

impl Stage {
    pub(super) fn show_snack(&mut self, error: bool, text: String, cx: &mut Context<Self>) {
        self.snack_id += 1;
        let id = self.snack_id;
        self.snack = Some(Snack {
            id,
            error,
            text: text.into(),
        });
        if !error {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SNACK_HIDE).await;
                let _ = this.update(cx, |this, cx| {
                    if this.snack.as_ref().is_some_and(|s| s.id == id) {
                        this.snack = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Redraw while a job runs, so its progress shows after
    /// `PROGRESS_DELAY` and moves.
    pub(super) fn tick_while_busy(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_TICK).await;
                let busy = this.update(cx, |this, cx| {
                    cx.notify();
                    this.job.is_some()
                });
                if !matches!(busy, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Save the edit as a new file next to the clip.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        if self.save_block().is_some() {
            return;
        }
        let (Some(clip), Some(ed)) = (&self.clip, &self.editor) else {
            return;
        };
        let Some(trim) = ed.trim else {
            return;
        };
        let source = clip.path.clone();
        let tracks: Vec<(usize, edit::TrackMix)> = match &ed.facts {
            Load::Ready(f) => f
                .audio
                .iter()
                .map(|t| t.stream)
                .zip(ed.mix.clone())
                .collect(),
            _ => Vec::new(),
        };
        let opts = edit::export_options(&trim, &tracks);
        let output = edit::output_path(&source, ed.format, |p| p.symlink_metadata().is_ok());
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU32::new(0));
        let task = {
            let (input, cancel, progress) = (source.clone(), cancel.clone(), progress.clone());
            cx.spawn(async move |this, cx| {
                let out = output.clone();
                let msg = cx
                    .background_executor()
                    .spawn(async move {
                        let result = revry_encode::export(
                            &input,
                            &out,
                            &opts,
                            &mut |f| progress.store((f as f32).to_bits(), Ordering::Relaxed),
                            &cancel,
                        );
                        match result {
                            Ok(()) => SaveMsg::Done,
                            Err(revry_encode::ExportError::Cancelled) => SaveMsg::Cancelled,
                            Err(e) => SaveMsg::Failed {
                                errno: e.errno(),
                                detail: e.to_string(),
                            },
                        }
                    })
                    .await;
                let _ = this.update(cx, |this, cx| this.on_save(msg, &output, cx));
            })
        };
        self.job_seq += 1;
        self.job = Some(Job {
            source,
            since: Instant::now(),
            kind: JobKind::Save { progress, cancel },
            _task: task,
        });
        Self::tick_while_busy(cx);
        cx.notify();
    }

    fn on_save(&mut self, msg: SaveMsg, output: &Path, cx: &mut Context<Self>) {
        let Some(job) = self.job.take() else {
            return;
        };
        let name = file_name(output);
        match msg {
            SaveMsg::Done => {
                self.show_snack(false, format!("Saved as {name}"), cx);
                cx.emit(StageEvent::Created {
                    path: output.to_path_buf(),
                    source: job.source,
                });
            }
            SaveMsg::Cancelled => {
                self.show_snack(false, "Save cancelled. No file was written.".into(), cx);
            }
            SaveMsg::Failed { errno, detail } => {
                let dir = output.parent().unwrap_or_else(|| Path::new("."));
                let text = edit::save_error_text(errno, &detail, dir);
                self.show_snack(true, format!("Save failed. {text}"), cx);
            }
        }
        cx.notify();
    }

    /// Send a Shrink job for the open clip to the daemon.
    pub fn start_shrink(&mut self, target_mb: u32, cx: &mut Context<Self>) {
        if self.shrink_block().is_some() {
            return;
        }
        let Some(clip) = &self.clip else {
            return;
        };
        let source = clip.path.clone();
        let cancel = ShrinkCancel::default();
        // The call blocks for the whole job on the background executor.
        // Cancel closes its socket, so it returns at once.
        let task = {
            let (socket, input, cancel) = (self.socket.clone(), source.clone(), cancel.clone());
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { daemon::shrink(&socket, &input, target_mb, &cancel) })
                    .await;
                let _ = this.update(cx, |this, cx| this.on_shrink(result, cx));
            })
        };
        self.job_seq += 1;
        self.job = Some(Job {
            source,
            since: Instant::now(),
            kind: JobKind::Shrink { target_mb, cancel },
            _task: task,
        });
        self.shrink_open = false;
        self.shrink_error = None;
        Self::tick_while_busy(cx);
        cx.notify();
    }

    fn on_shrink(&mut self, result: std::io::Result<Response>, cx: &mut Context<Self>) {
        let Some(job) = self.job.take() else {
            return;
        };
        let JobKind::Shrink { target_mb, cancel } = &job.kind else {
            return;
        };
        let (error, text) = match result {
            Ok(Response::Shrunk(path)) => {
                let text = format!("Shrunk to {target_mb} MB: {}", file_name(&path));
                cx.emit(StageEvent::Created {
                    path,
                    source: job.source.clone(),
                });
                (false, text)
            }
            Ok(Response::Error(e)) => (
                true,
                format!("Shrink failed: {e}. The original clip is unchanged."),
            ),
            Ok(other) => (
                true,
                format!("Shrink failed: the daemon gave an unexpected answer ({other:?})."),
            ),
            Err(_) if cancel.is_cancelled() => {
                (false, "Shrink cancelled. No file was kept.".to_string())
            }
            Err(e) => (
                true,
                format!(
                    "Shrink failed: no answer from the daemon ({e}). \
                     Check the daemon status in the sidebar, then try again."
                ),
            ),
        };
        self.show_snack(error, text, cx);
    }

    /// Make the custom size field. It needs a window, so the first render
    /// makes it.
    pub(super) fn ensure_shrink_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shrink_input.is_some() {
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .step(1.0)
                .min(f64::from(SHRINK_MIN_MB))
                .max(f64::from(SHRINK_MAX_MB))
                .default_value("8")
        });
        self._input_subs
            .push(cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.shrink_custom(cx);
                }
            }));
        self.shrink_input = Some(input);
    }

    fn shrink_custom(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.shrink_input else {
            return;
        };
        let value = input.read(cx).value();
        match edit::parse_shrink_mb(&value) {
            Ok(mb) => self.start_shrink(mb, cx),
            Err(e) => {
                self.shrink_error = Some(e);
                cx.notify();
            }
        }
    }

    /// The action strip: the size estimate, Save and Shrink, or the
    /// progress of the running job with Cancel.
    pub(super) fn render_actions(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let strip = h_flex().id("action-strip").flex_shrink_0().gap(space::SM);
        if let Some(job) = &self.job
            && job.since.elapsed() >= PROGRESS_DELAY
        {
            let status = match &job.kind {
                JobKind::Save { progress, .. } => {
                    let progress = f32::from_bits(progress.load(Ordering::Relaxed));
                    h_flex()
                        .gap(space::SM)
                        .child(
                            Progress::new("save-progress")
                                .w(size::PROGRESS_W)
                                .value(progress * 100.0)
                                .color(look.c(|p| p.text)),
                        )
                        .child(
                            div()
                                .id("job-status")
                                .w(size::PROGRESS_W)
                                .font_family(look.mono_font())
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text))
                                .child(format!("Saving {:.0} %", progress * 100.0))
                                .test_support(),
                        )
                }
                JobKind::Upload {
                    label, progress, ..
                } => {
                    let progress = f32::from_bits(progress.load(Ordering::Relaxed));
                    h_flex()
                        .gap(space::SM)
                        .child(
                            Progress::new("upload-progress")
                                .w(size::PROGRESS_W)
                                .value(progress * 100.0)
                                .color(look.c(|p| p.text)),
                        )
                        .child(
                            div()
                                .id("job-status")
                                .font_family(look.mono_font())
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text))
                                .child(format!("{label} {:.0} %", progress * 100.0))
                                .tooltip({
                                    let tip: SharedString = format!("Uploading to {label}").into();
                                    move |window, cx| {
                                        gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                            .build(window, cx)
                                    }
                                })
                                .test_support(),
                        )
                }
                JobKind::Shrink { target_mb, .. } => h_flex()
                    .gap(space::SM)
                    .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                    .child(
                        div()
                            .id("job-status")
                            .text_size(text::DETAIL)
                            .text_color(look.c(|p| p.text))
                            .child(format!("Shrinking to {target_mb} MB"))
                            .test_support(),
                    ),
            };
            let busy = strip.child(status).child(
                Button::new("cancel-job")
                    .small()
                    .outline()
                    .label("Cancel")
                    .tooltip("Cancel (Esc)")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
            );
            return reveal(busy, ("actions-busy", self.job_seq as usize), cx);
        }
        let estimate = self
            .editor
            .as_ref()
            .filter(|_| self.is_ready())
            .and_then(super::Editor::estimate);
        let save_reason = self.save_block().map(edit::SaveBlock::reason);
        let save_tip: SharedString = match save_reason {
            Some(reason) => format!("Save (Ctrl+S). {reason}").into(),
            None => "Save a new file next to the clip (Ctrl+S)".into(),
        };
        let idle = strip
            .when_some(estimate, |el, bytes| {
                el.child(
                    div()
                        .id("size-estimate")
                        .font_family(look.mono_font())
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.text_muted))
                        .child(format!("≈ {}", format_size(bytes)))
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(
                                "Estimated size of the saved file",
                            )
                            .build(window, cx)
                        })
                        .test_support(),
                )
            })
            .child(
                Button::new("save")
                    .small()
                    .primary()
                    .label("Save")
                    .tooltip(save_tip)
                    .disabled(save_reason.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .child(self.render_shrink(look, cx))
            .child(self.render_upload(look, cx));
        reveal(idle, ("actions-idle", self.job_seq as usize), cx)
    }

    fn render_shrink(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let button = Button::new("shrink")
            .small()
            .outline()
            .label("Shrink")
            .dropdown_caret(true);
        if let Some(reason) = self.shrink_block() {
            return button
                .tooltip(format!("Shrink (Ctrl+Shift+S). {reason}"))
                .disabled(true)
                .into_any_element();
        }
        let stage = cx.entity();
        let entity = stage.clone();
        let look = *look;
        Popover::new("shrink-popover")
            .anchor(Anchor::TopRight)
            .trigger(
                button
                    .tooltip("Shrink to a target size (Ctrl+Shift+S)")
                    .selected(self.shrink_open),
            )
            .open(self.shrink_open)
            .on_open_change(move |open, _, cx| {
                entity.update(cx, |this, cx| {
                    this.shrink_open = *open;
                    if *open {
                        this.upload_open = false;
                        this.shrink_error = None;
                    }
                    cx.notify();
                });
            })
            .content(move |_, _, cx| {
                let this = stage.read(cx);
                let trimmed = this.trim().is_some_and(|t| !t.is_full());
                let error = this.shrink_error.clone();
                let input = this.shrink_input.clone();
                let clip_bytes = this.clip.as_ref().map_or(0, |c| c.bytes);
                let presets = SHRINK_PRESETS.map(|(tier, mb)| {
                    let stage = stage.clone();
                    let mut tip = format!("Shrink to {mb} MB, the {tier} upload limit");
                    if clip_bytes <= u64::from(mb) * 1_000_000 {
                        tip.push_str(
                            ". The clip is smaller already. Shrink still makes an H.264 \
                             copy with one audio track, which Discord can play.",
                        );
                    }
                    Button::new(("shrink-preset", mb as usize))
                        .small()
                        .outline()
                        .label(format!("{tier} {mb} MB"))
                        .tooltip(tip)
                        .on_click(move |_, _, cx| {
                            stage.update(cx, |this, cx| this.start_shrink(mb, cx));
                        })
                });
                let custom_stage = stage.clone();
                v_flex()
                    .id("shrink-content")
                    .w(size::POPOVER_W)
                    .gap(space::SM)
                    .child(
                        div()
                            .text_size(text::BODY)
                            .text_color(look.c(|p| p.text))
                            .child("Shrink to a size"),
                    )
                    .child(
                        div()
                            .text_size(text::DETAIL)
                            .text_color(look.c(|p| p.text_muted))
                            .child(
                                "The daemon makes a smaller MP4 next to the clip. \
                                 The clip stays as it is.",
                            ),
                    )
                    .when(trimmed, |el| {
                        el.child(
                            div()
                                .id("shrink-trim-note")
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text_muted))
                                .child(
                                    "Shrink uses the whole clip, not the In and Out range. \
                                     Save the trim first, then shrink the new clip.",
                                ),
                        )
                    })
                    .child(h_flex().gap(space::SM).children(presets))
                    .child(
                        h_flex()
                            .gap(space::SM)
                            .when_some(input, |el, input| {
                                el.child(
                                    NumberInput::new(&input)
                                        .small()
                                        .w(size::NUMBER_W)
                                        .accessibility_label("Custom size in MB"),
                                )
                            })
                            .child(
                                div()
                                    .text_size(text::DETAIL)
                                    .text_color(look.c(|p| p.text_muted))
                                    .child("MB"),
                            )
                            .child(
                                Button::new("shrink-custom")
                                    .small()
                                    .outline()
                                    .label("Shrink")
                                    .tooltip("Shrink to the custom size (Enter)")
                                    .on_click(move |_, _, cx| {
                                        custom_stage.update(cx, |this, cx| this.shrink_custom(cx));
                                    }),
                            ),
                    )
                    .when_some(error, |el, error| {
                        el.child(
                            div()
                                .id("shrink-error")
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.danger_text))
                                .child(error)
                                .test_support(),
                        )
                    })
                    .test_support()
            })
            .into_any_element()
    }

    /// The message at the bottom of the stage.
    pub(super) fn render_snack(&self, look: &Look, cx: &mut Context<Self>) -> Option<AnyElement> {
        let snack = self.snack.as_ref()?;
        let color = if snack.error {
            look.c(|p| p.danger_text)
        } else {
            look.c(|p| p.text)
        };
        let id = ("snack", snack.id as usize);
        Some(reveal(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .p(space::LG)
                .child(
                    h_flex()
                        .id("snack")
                        .max_w(size::SNACK_W)
                        .gap(space::MD)
                        .px(space::MD)
                        .py(space::SM)
                        .bg(look.c(|p| p.panel))
                        .border_1()
                        .border_color(look.c(|p| p.border))
                        .rounded(size::RADIUS_LG)
                        .when(snack.error, |el| {
                            el.child(
                                gpui_kit::component::Icon::new(IconName::TriangleAlert)
                                    .small()
                                    .text_color(color),
                            )
                        })
                        .child(
                            div()
                                .id("snack-text")
                                .flex_1()
                                .min_w_0()
                                .text_size(text::BODY)
                                .text_color(color)
                                .child(snack.text.clone())
                                .test_support(),
                        )
                        .child(
                            Button::new("snack-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Close (Esc)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.snack = None;
                                    cx.notify();
                                })),
                        )
                        .test_support(),
                ),
            id,
            cx,
        ))
    }
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}
