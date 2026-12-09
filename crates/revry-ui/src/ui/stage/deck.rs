//! The editor deck under the transport: the tab row, "Video & Trim" (ruler,
//! thumbnail strip, In and Out handles, output format) and "Audio" (one
//! lane per track with mute and volume).

use std::time::Duration;

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::slider::Slider;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, CursorStyle, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, ParentElement, Pixels, StatefulInteractiveElement, Styled,
    StyledImage, canvas, div, img, relative,
};

use super::{Load, Stage, reveal, tick_steps};
use crate::edit::{self, Format, Handle};
use crate::library::{format_duration, format_timecode};
use crate::tokens::{DIM_OUTSIDE, HANDLE_HOVER, Look, size, space, text};

/// The tabs of the deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckTab {
    Trim,
    Audio,
}

/// Keys of the first audio tracks (Alt+1 to Alt+4).
const MUTE_KEYS: usize = 4;

impl Stage {
    pub(super) fn render_deck(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.tab {
            DeckTab::Trim => self.render_trim(look, cx),
            DeckTab::Audio => self.render_audio(look, cx),
        };
        v_flex()
            .id("deck")
            .flex_shrink_0()
            .bg(look.c(|p| p.panel))
            .border_t_1()
            .border_color(look.c(|p| p.border))
            .child(self.render_tab_row(look, cx))
            .child(
                div()
                    .h(size::DECK_BODY)
                    .border_t_1()
                    .border_color(look.c(|p| p.border))
                    .child(reveal(
                        div().size_full().child(body),
                        ("deck-body", self.tab_seq as usize),
                        cx,
                    )),
            )
    }

    fn render_tab_row(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let right = match self.tab {
            DeckTab::Trim => self.render_marks(look, cx).into_any_element(),
            DeckTab::Audio => div()
                .text_size(text::DETAIL)
                .text_color(look.c(|p| p.text_muted))
                .child("Applies to the saved file. The preview plays without sound.")
                .into_any_element(),
        };
        let tab = |id: &'static str, label: &'static str, key: &str, which: DeckTab| {
            let selected = self.tab == which;
            Button::new(id)
                .ghost()
                .small()
                .label(label)
                .tooltip(format!("{label} ({key})"))
                .selected(selected)
                .on_click(cx.listener(move |this, _, _, cx| this.set_tab(which, cx)))
        };
        h_flex()
            .id("deck-tabs")
            .h(size::BAR)
            .px(space::MD)
            .gap(space::XS)
            .child(tab("tab-trim", "Video & Trim", "Ctrl+1", DeckTab::Trim))
            .child(tab("tab-audio", "Audio", "Ctrl+2", DeckTab::Audio))
            .child(div().flex_1())
            .child(right)
    }

    /// In, Out, length and the output format.
    fn render_marks(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let trim = self.trim();
        let ed = self.editor.as_ref();
        let format = ed.map(|e| e.format);
        let busy = self.job.is_some() || trim.is_none();
        let mark = |id: &'static str, label: &'static str, value: Option<Duration>| {
            h_flex()
                .id(id)
                .w(size::MARK_W)
                .gap(space::XS)
                .text_size(text::DETAIL)
                .child(div().text_color(look.c(|p| p.text_muted)).child(label))
                .child(
                    div()
                        .font_family(look.mono_font())
                        .text_color(look.c(|p| p.text))
                        .child(value.map_or_else(|| "--".to_string(), format_timecode)),
                )
        };
        let fmt = |f: Format| {
            Button::new(("format", f as usize))
                .ghost()
                .xsmall()
                .label(f.label())
                .tooltip(format!("Save as {} (F switches)", f.label()))
                .selected(format == Some(f))
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| this.set_format(f, cx)))
        };
        h_flex()
            .gap(space::MD)
            .child(mark("mark-in", "In", trim.map(|t| t.start())))
            .child(mark("mark-out", "Out", trim.map(|t| t.end())))
            .child(
                div()
                    .id("mark-length")
                    .font_family(look.mono_font())
                    .text_size(text::DETAIL)
                    .text_color(look.c(|p| p.text_muted))
                    .child(trim.map_or_else(String::new, |t| format_duration(t.length()))),
            )
            .child(
                h_flex()
                    .gap(space::XXS)
                    .pl(space::SM)
                    .border_l_1()
                    .border_color(look.c(|p| p.border))
                    .child(fmt(Format::Mkv))
                    .child(fmt(Format::Mp4)),
            )
    }

    /// The fraction of the strip under `x`, not clamped.
    fn strip_fraction(&self, x: Pixels) -> f32 {
        let b = self.strip_bounds.get();
        let w = b.size.width.as_f32();
        if w <= 0.0 {
            return 0.0;
        }
        (x - b.origin.x).as_f32() / w
    }

    fn strip_press(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let at = self.strip_fraction(x);
        let width = self.strip_bounds.get().size.width.as_f32().max(1.0);
        let tolerance = size::HANDLE_HIT.as_f32() / width;
        let handle = self
            .trim()
            .and_then(|t| edit::pick_handle(&t, at, tolerance));
        if let Some(ed) = self.editor.as_mut() {
            ed.drag = handle;
        }
        self.strip_move(x, cx);
    }

    fn strip_move(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let at = self.strip_fraction(x).clamp(0.0, 1.0);
        let t = self.duration().mul_f32(at);
        let Some(ed) = self.editor.as_mut() else {
            return;
        };
        let to = match (ed.drag, ed.trim.as_mut()) {
            (Some(Handle::In), Some(trim)) => {
                trim.set_start(edit::snap_back(&ed.keyframes, t));
                trim.start()
            }
            (Some(Handle::Out), Some(trim)) => {
                trim.set_end(t);
                trim.end()
            }
            _ => t,
        };
        // The picture follows the pointer. Skip seeks under one frame at
        // 60 fps.
        if to.abs_diff(self.position) >= Duration::from_millis(16) {
            self.seek(to, cx);
        } else {
            cx.notify();
        }
    }

    fn strip_release(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = self.editor.as_mut()
            && ed.drag.take().is_some()
        {
            cx.notify();
        }
    }

    fn render_trim(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let Some(ed) = &self.editor else {
            return div().into_any_element();
        };
        let ready = self.is_ready() && ed.trim.is_some();
        let loaded = ed.strip.iter().all(Option::is_some);
        let (a, b) = ed.trim.map_or((0.0, 1.0), |t| t.fractions());
        let playhead = edit::fraction(self.position, self.duration());
        let bounds = self.strip_bounds.clone();
        let signal = look.c(|p| p.signal);
        let dim = look.c(|p| p.panel).opacity(DIM_OUTSIDE);
        let frames = ed.strip.iter().enumerate().map(|(n, slot)| {
            let cell = div()
                .id(("strip-frame", n))
                .flex_1()
                .h_full()
                .overflow_hidden()
                .bg(look.c(|p| p.stage));
            match slot {
                Some(Ok(path)) => {
                    cell.child(img(path.clone()).size_full().object_fit(ObjectFit::Cover))
                }
                Some(Err(_)) => cell,
                None => cell.bg(look.c(|p| p.hover)),
            }
        });
        let handle = |id: &'static str, left: bool| {
            let grip = div()
                .w(size::HAIRLINE)
                .h(size::GRIP_H)
                .bg(look.c(|p| p.stage));
            let block = div()
                .id(if left {
                    "handle-in-grip"
                } else {
                    "handle-out-grip"
                })
                .absolute()
                .top_0()
                .bottom_0()
                .w(size::HANDLE_W)
                .cursor(CursorStyle::ResizeLeftRight)
                .hover(|s| s.bg(signal.opacity(HANDLE_HOVER)))
                .flex()
                .items_center()
                .justify_center()
                .bg(signal)
                .child(grip);
            // A zero-width anchor at the mark. In hangs to its left, Out
            // to its right, so neither covers the range.
            div()
                .id(id)
                .absolute()
                .top_0()
                .bottom_0()
                .left(relative(if left { a } else { b }))
                .w(Pixels::ZERO)
                .child(if left {
                    block.right_0().rounded_l(size::RADIUS)
                } else {
                    block.left_0().rounded_r(size::RADIUS)
                })
        };
        let track = div()
            .relative()
            .size_full()
            .child(
                canvas(move |bnd, _, _| bounds.set(bnd), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(reveal(
                h_flex().size_full().children(frames),
                (
                    "strip-frames",
                    (self.editor_seq * 2 + u64::from(loaded)) as usize,
                ),
                cx,
            ))
            .when(ready, |el| {
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(relative(a))
                        .bg(dim),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(relative(b))
                        .right_0()
                        .bg(dim),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(relative(a))
                        .w(relative(b - a))
                        .h(size::RANGE_EDGE)
                        .bg(signal),
                )
                .child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left(relative(a))
                        .w(relative(b - a))
                        .h(size::RANGE_EDGE)
                        .bg(signal),
                )
                .child(
                    div()
                        .id("strip-playhead")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(relative(playhead))
                        .w(size::PLAYHEAD_W)
                        .bg(look.c(|p| p.playhead)),
                )
                .child(handle("handle-in", true))
                .child(handle("handle-out", false))
            });
        let strip = div()
            .id("strip")
            .h(size::STRIP)
            .px(size::HANDLE_W)
            .when(ready, |el| {
                el.cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            this.strip_press(ev.position.x, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                        let dragging = this.editor.as_ref().is_some_and(|e| e.drag.is_some());
                        if ev.pressed_button == Some(MouseButton::Left) && dragging {
                            this.strip_move(ev.position.x, cx);
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.strip_release(cx)),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.strip_release(cx)),
                    )
            })
            .child(track)
            .test_support();
        v_flex()
            .id("trim-body")
            .size_full()
            .px(space::LG)
            .py(space::SM)
            .gap(space::XS)
            .child(self.render_ruler(look))
            .child(strip)
            .into_any_element()
    }

    /// Time labels over the strip at each major tick.
    fn render_ruler(&self, look: &Look) -> impl IntoElement {
        let duration = self.duration();
        let secs = duration.as_secs_f32();
        let (major, _) = tick_steps(duration);
        let labels: Vec<(f32, String)> = if secs > 0.0 {
            let count = (secs / major).floor() as u32;
            // A label at the right end would hang out of the deck.
            (0..=count)
                .map(|n| n as f32 * major)
                .filter(|t| t / secs < 0.95)
                .map(|t| (t / secs, format_duration(Duration::from_secs_f32(t))))
                .collect()
        } else {
            Vec::new()
        };
        div()
            .h(size::RULER)
            .mx(size::HANDLE_W)
            .relative()
            .children(labels.into_iter().map(|(at, label)| {
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(at))
                    .flex()
                    .items_end()
                    .gap(space::XXS)
                    .child(div().w(size::HAIRLINE).h_full().bg(look.c(|p| p.tick)))
                    .child(
                        div()
                            .font_family(look.mono_font())
                            .text_size(text::DETAIL)
                            .text_color(look.c(|p| p.text_muted))
                            .child(label),
                    )
            }))
    }

    fn render_audio(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let Some(ed) = &self.editor else {
            return div().into_any_element();
        };
        let center = || {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text_muted))
        };
        let facts = match &ed.facts {
            Load::Loading => {
                return center()
                    .id("audio-loading")
                    .child(Spinner::new().color(look.c(|p| p.text_muted)))
                    .into_any_element();
            }
            Load::Failed(e) => {
                return center()
                    .id("audio-error")
                    .text_color(look.c(|p| p.danger_text))
                    .child(format!(
                        "Cannot read the audio tracks: {e}. Save still copies them unchanged."
                    ))
                    .into_any_element();
            }
            Load::Ready(facts) => facts,
        };
        if facts.audio.is_empty() {
            return center()
                .id("audio-empty")
                .child("This clip has no audio tracks.")
                .test_support()
                .into_any_element();
        }
        let busy = self.job.is_some();
        let lanes = facts.audio.iter().enumerate().map(|(ix, track)| {
            let mix = ed.mix.get(ix).copied().unwrap_or_default();
            let key = if ix < MUTE_KEYS {
                format!(" (Alt+{})", ix + 1)
            } else {
                String::new()
            };
            // The kit has no speaker icon: a "Mute" toggle, as on a mixer.
            let tip = if mix.muted {
                format!("Unmute {}{key}", track.title)
            } else {
                format!("Mute {}{key}", track.title)
            };
            let readout = if mix.output_gain() == 0.0 {
                "Muted".to_string()
            } else {
                format!("{:.0} %", mix.gain * 100.0)
            };
            let name_color = if mix.muted {
                look.c(|p| p.text_muted)
            } else {
                look.c(|p| p.text)
            };
            h_flex()
                .id(("lane", ix))
                .h(size::LANE)
                .px(space::LG)
                .gap(space::MD)
                .child(
                    Button::new(("mute", ix))
                        .ghost()
                        .small()
                        .label("Mute")
                        .tooltip(tip)
                        .selected(mix.muted)
                        .toggled(mix.muted)
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_mute(ix, cx))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(text::BODY)
                        .text_color(name_color)
                        .child(track.title.clone()),
                )
                .when_some(ed.sliders.get(ix), |el, slider| {
                    el.child(
                        div().w(size::SLIDER_W).child(
                            Slider::new(slider)
                                .horizontal()
                                .disabled(mix.muted || busy)
                                .accessibility_label(format!("{} volume", track.title)),
                        ),
                    )
                })
                .child(
                    div()
                        .w(size::PERCENT_W)
                        .text_right()
                        .font_family(look.mono_font())
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.text_muted))
                        .child(readout),
                )
        });
        reveal(
            v_flex()
                .id("audio-lanes")
                .size_full()
                .py(space::XS)
                .overflow_y_scroll()
                .children(lanes),
            ("audio-lanes", self.editor_seq as usize),
            cx,
        )
    }
}
