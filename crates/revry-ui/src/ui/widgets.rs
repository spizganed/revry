//! Small shared pieces. Each reads the active `Look`.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::spring;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::{Disableable, Selectable, Sizable, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Div, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement, Rems, RenderOnce,
    SharedString, Stateful, Styled, Window, div, relative, transparent_black,
};

use crate::tokens::{Look, Motion, size, space, text};

/// A key cap: a hotkey in mono type inside a hairline box.
pub fn keycap(label: impl Into<SharedString>, look: &Look) -> Div {
    div()
        .px(space::XS)
        .border_1()
        .border_color(look.c(|p| p.border))
        .rounded(size::RADIUS)
        .bg(look.c(|p| p.panel))
        .font_family(look.mono_font())
        .text_size(text::DETAIL)
        .text_color(look.c(|p| p.text))
        .child(label.into())
}

/// A round status mark.
pub fn dot(color: Hsla) -> Div {
    div()
        .flex_shrink_0()
        .size(size::DOT)
        .rounded_full()
        .bg(color)
}

/// A centered message block: heading, body and optional extra row.
pub fn message(
    heading: impl Into<SharedString>,
    body: impl Into<SharedString>,
    look: &Look,
) -> Div {
    gpui_kit::component::v_flex()
        .max_w(size::MESSAGE_W)
        .gap(space::XS)
        .items_center()
        .child(
            div()
                .text_size(text::TITLE)
                .text_color(look.c(|p| p.text))
                .child(heading.into()),
        )
        .child(
            div()
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text_muted))
                .text_center()
                .child(body.into()),
        )
}

/// A row of a hint: text, key cap, text.
pub fn key_hint(before: &str, key: &str, after: &str, look: &Look) -> Div {
    h_flex()
        .gap(space::XS)
        .text_size(text::BODY)
        .text_color(look.c(|p| p.text_muted))
        .child(before.to_string())
        .child(keycap(key.to_string(), look))
        .child(after.to_string())
}

/// Style a button as one choice of a set (a deck tab, a segment): no fill
/// of its own, main text when selected, muted text otherwise. The set
/// draws its selection mark (`SlideMark`) behind or under it. A disabled
/// choice keeps the kit disabled colours.
pub fn choice(button: Button, selected: bool, disabled: bool, look: &Look) -> Button {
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
pub struct SlideMark {
    pub id: ElementId,
    pub at: usize,
    pub count: usize,
    /// The mark without its horizontal place and width.
    pub mark: Div,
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

/// One choice of a segmented control.
pub struct Segment {
    pub label: SharedString,
    pub tooltip: SharedString,
    /// The reason when the choice cannot work.
    pub disabled: Option<SharedString>,
}

impl Segment {
    pub fn new(label: impl Into<SharedString>, tooltip: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tooltip: tooltip.into(),
            disabled: None,
        }
    }

    pub fn disabled_because(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.disabled = reason.map(Into::into);
        self
    }
}

/// A segmented control like the format switch of the deck: a hairline
/// track on the canvas, segments of one width and a thumb in the
/// `selected` colour that slides to the selected segment (Slide). No
/// selection hides the thumb (a custom value). `on_pick` gets the index.
pub fn segmented(
    id: &'static str,
    segments: Vec<Segment>,
    selected: Option<usize>,
    width: Rems,
    look: &Look,
    on_pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let on_pick = Rc::new(on_pick);
    let count = segments.len();
    let buttons = segments.into_iter().enumerate().map(|(ix, s)| {
        let on_pick = on_pick.clone();
        let disabled = s.disabled.is_some();
        let tip: SharedString = match &s.disabled {
            Some(reason) => format!("{}. {reason}", s.tooltip).into(),
            None => s.tooltip.clone(),
        };
        choice(
            Button::new((id, ix)).xsmall(),
            selected == Some(ix),
            disabled,
            look,
        )
        .w(width)
        .h_full()
        .label(s.label)
        .tooltip(tip)
        .disabled(disabled)
        .on_click(move |_, window, cx| on_pick(ix, window, cx))
    });
    h_flex()
        .id(id)
        .relative()
        .flex_shrink_0()
        .h(size::SEGMENT_H)
        .p(space::XXS)
        .bg(look.c(|p| p.canvas))
        .border_1()
        .border_color(look.c(|p| p.border))
        .rounded(size::RADIUS)
        .child(
            // The thumb sits behind the segments, inside the padding.
            div().absolute().inset(space::XXS).child(SlideMark {
                id: ElementId::NamedChild(Arc::new(id.into()), "thumb".into()),
                at: selected.unwrap_or(0),
                count,
                mark: div()
                    .top_0()
                    .rounded(size::RADIUS)
                    .bg(look.c(|p| p.selected))
                    .border_1()
                    .border_color(look.c(|p| p.tick))
                    .when(selected.is_none(), |el| el.invisible()),
            }),
        )
        .children(buttons)
}

/// The Recommended button: the only Emerald fill. Disabled with a reason
/// when the values are already the recommended ones.
pub fn recommended_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    already: bool,
    look: &Look,
    cx: &App,
) -> Button {
    let tooltip: SharedString = tooltip.into();
    let button = Button::new(id).small().label(label);
    if already {
        return button
            .outline()
            .disabled(true)
            .tooltip(format!("{tooltip}. These are the recommended values now."));
    }
    button
        .custom(
            ButtonCustomVariant::new(cx)
                .color(look.c(|p| p.recommended))
                .foreground(look.c(|p| p.recommended_text))
                .hover(look.c(|p| p.recommended_hover))
                .hover_foreground(look.c(|p| p.recommended_text))
                .active(look.c(|p| p.recommended_hover))
                .shadow(false),
        )
        // The custom variant fills at rest with a 20 % tint of `color`.
        // The text colour is for the full fill, so set the fill here.
        .bg(look.c(|p| p.recommended))
        .tooltip(tooltip)
}

/// A settings row: a label column (title and an optional hint) and the
/// control.
pub fn field_row(
    title: impl Into<SharedString>,
    hint: Option<SharedString>,
    control: impl IntoElement,
    look: &Look,
) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap(space::LG)
        .py(space::SM)
        .child(
            gpui_kit::component::v_flex()
                .w(size::LABEL_W)
                .flex_shrink_0()
                .pt(space::XS)
                .gap(space::XXS)
                .child(
                    div()
                        .text_size(text::BODY)
                        .text_color(look.c(|p| p.text))
                        .child(title.into()),
                )
                .when_some(hint, |el, hint| {
                    el.child(
                        div()
                            .text_size(text::DETAIL)
                            .text_color(look.c(|p| p.text_muted))
                            .child(hint),
                    )
                }),
        )
        // Controls keep their own width: a segment track or a button does
        // not stretch to the row. A control that fills the row sets
        // `w_full` itself.
        .child(
            gpui_kit::component::v_flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .child(control),
        )
}

/// A muted note line.
pub fn note(text_: impl Into<SharedString>, look: &Look) -> Div {
    div()
        .text_size(text::DETAIL)
        .text_color(look.c(|p| p.text_muted))
        .child(text_.into())
}

/// An error line: a warning icon and the text in `danger_text`.
pub fn error_line(
    id: impl Into<ElementId>,
    text_: impl Into<SharedString>,
    look: &Look,
) -> Stateful<Div> {
    let color = look.c(|p| p.danger_text);
    h_flex()
        .id(id)
        .items_start()
        .gap(space::XS)
        .text_size(text::DETAIL)
        .text_color(color)
        .child(
            gpui_kit::component::Icon::new(gpui_kit::component::IconName::TriangleAlert)
                .xsmall()
                .text_color(color)
                .mt(space::XXS),
        )
        .child(div().flex_1().min_w_0().child(text_.into()))
}
