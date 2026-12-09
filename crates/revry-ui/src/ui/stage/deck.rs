//! The editor deck under the transport: the tab row, "Video & Trim" (ruler,
//! thumbnail strip, In and Out handles, output format) and "Audio" (one
//! lane per track with mute and volume).

use std::time::Duration;

use gpui_kit::TestSupportExt;
use gpui_kit::base::spring;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::slider::Slider;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, CursorStyle, Div, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement, Pixels, RenderOnce,
    StatefulInteractiveElement, Styled, StyledImage, Window, canvas, div, img, relative,
    transparent_black,
};

use super::{Load, Stage, reveal, tick_steps};
use crate::assets::{VOLUME_ON, VOLUME_X};
use crate::edit::{self, Format, Handle};
use crate::library::{format_duration, format_timecode};
use crate::tokens::{DIM_OUTSIDE, HANDLE_HOVER, Look, Motion, size, space, text};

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
            choice(Button::new(id).small(), selected, false, look)
                .w(size::TAB_W)
                .label(label)
                .tooltip(format!("{label} ({key})"))
                .on_click(cx.listener(move |this, _, _, cx| this.set_tab(which, cx)))
        };
        let tabs = h_flex()
            .id("deck-tabs")
            .relative()
            .h_full()
            .child(tab("tab-trim", "Video & Trim", "Ctrl+1", DeckTab::Trim))
            .child(tab("tab-audio", "Audio", "Ctrl+2", DeckTab::Audio))
            .child(SlideMark {
                id: "tab-line",
                at: self.tab as usize,
                count: 2,
                mark: div().bottom_0().h(size::TAB_LINE).bg(look.c(|p| p.text)),
            });
        h_flex()
            .h(size::BAR)
            .px(space::MD)
            .gap(space::LG)
            .child(tabs)
            .child(div().flex_1())
            .child(right)
    }

    /// The trim readout (In, Out, length) and the format switch.
    fn render_marks(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let trim = self.trim();
        let format = self.editor.as_ref().map(|e| e.format);
        let busy = self.job.is_some() || trim.is_none();
        let pair = |id: &'static str, label: &'static str, value: String| {
            h_flex()
                .id(id)
                .gap(space::XS)
                .child(div().text_color(look.c(|p| p.text_muted)).child(label))
                .child(
                    div()
                        .font_family(look.mono_font())
                        .text_color(look.c(|p| p.text))
                        .child(value),
                )
        };
        let time =
            |value: Option<Duration>| value.map_or_else(|| "--".to_string(), format_timecode);
        let readout = h_flex()
            .id("trim-readout")
            .gap(space::MD)
            .text_size(text::DETAIL)
            .child(pair("mark-in", "In", time(trim.map(|t| t.start()))))
            .child(pair("mark-out", "Out", time(trim.map(|t| t.end()))))
            .child(pair(
                "mark-length",
                "Length",
                trim.map_or_else(|| "--".to_string(), |t| format_duration(t.length())),
            ));
        let segment = |f: Format| {
            choice(
                Button::new(("format", f as usize)).xsmall(),
                format == Some(f),
                busy,
                look,
            )
            .w(size::SEGMENT_W)
            .h_full()
            .label(f.label())
            .tooltip(format!("Save as {} (F switches)", f.label()))
            .disabled(busy)
            .on_click(cx.listener(move |this, _, _, cx| this.set_format(f, cx)))
        };
        let switch = h_flex()
            .id("format-switch")
            .relative()
            .h(size::SEGMENT_H)
            .p(space::XXS)
            .bg(look.c(|p| p.canvas))
            .border_1()
            .border_color(look.c(|p| p.border))
            .rounded(size::RADIUS)
            .child(
                // The thumb sits behind the segments, inside the padding.
                div().absolute().inset(space::XXS).child(SlideMark {
                    id: "format-thumb",
                    at: format.map_or(0, |f| f as usize),
                    count: 2,
                    mark: div()
                        .top_0()
                        .rounded(size::RADIUS)
                        .bg(look.c(|p| p.selected))
                        .border_1()
                        .border_color(look.c(|p| p.tick))
                        .when(format.is_none(), |el| el.invisible()),
                }),
            )
            .child(segment(Format::Mkv))
            .child(segment(Format::Mp4));
        h_flex().gap(space::LG).child(readout).child(switch)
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
                        .w(size::STRIP_PLAYHEAD_W)
                        .bg(signal),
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
            .justify_center()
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
            let (tip, icon) = if mix.muted {
                (format!("Unmute {}{key}", track.title), VOLUME_X)
            } else {
                (format!("Mute {}{key}", track.title), VOLUME_ON)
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
                    // The icon fades in when it changes (Reveal).
                    Button::new(("mute", ix))
                        .ghost()
                        .w(size::TARGET)
                        .h(size::TARGET)
                        .child(reveal(
                            Icon::empty().path(icon).w(size::ICON).h(size::ICON),
                            ("mute-icon", ix * 2 + usize::from(mix.muted)),
                            cx,
                        ))
                        .accessibility_label(format!("Mute {}", track.title))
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

/// Style a button as one choice of a set (a deck tab, a segment): no fill
/// of its own, main text when selected, muted text otherwise. The set
/// draws its selection mark (`SlideMark`) behind or under it. A disabled
/// choice keeps the kit disabled colours.
fn choice(button: Button, selected: bool, disabled: bool, look: &Look) -> Button {
    button
        .ghost()
        .selected(selected)
        .bg(transparent_black())
        .when(!disabled, |b| {
            b.text_color(if selected {
                look.c(|p| p.text)
            } else {
                look.c(|p| p.text_muted)
            })
        })
}

/// The selection mark of a set of equal-width choices: the deck tab
/// underline or the thumb of a segmented control. It slides to choice
/// `at` with the Slide spring; with reduced motion it moves at once. Place
/// it in a `relative` parent as wide as the choices.
#[derive(IntoElement)]
struct SlideMark {
    id: &'static str,
    at: usize,
    count: usize,
    /// The mark without its horizontal place and width.
    mark: Div,
}

impl RenderOnce for SlideMark {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let share = 1.0 / self.count.max(1) as f32;
        let at = spring(self.id, self.at as f32, Motion::slide_spring(), window, cx);
        self.mark
            .absolute()
            .bottom_0()
            .left(relative(at * share))
            .w(relative(share))
    }
}
