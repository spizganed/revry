//! Small shared pieces. Each reads the active `Look`.

use gpui_kit::component::h_flex;
use gpui_kit::{Div, Hsla, ParentElement, SharedString, Styled, div};

use crate::tokens::{Look, size, space, text};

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
