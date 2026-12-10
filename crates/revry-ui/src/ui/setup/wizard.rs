//! The first-launch wizard: five cards (spec section 3.4). It fills the
//! window on the first start only (no `config.toml` yet). Settings can
//! open it again.

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div,
};
use revry_core::Config;

use super::{Mode, Setup};
use crate::setup::{self, Category, Step};
use crate::tokens::{Look, size, space, text};
use crate::ui::stage::reveal;
use crate::ui::widgets::{field_row, note, recommended_button};

impl Setup {
    /// Go to the next card, or finish on the last one.
    pub fn wizard_next(&mut self, cx: &mut Context<Self>) {
        let Mode::Wizard(step) = self.mode else {
            return;
        };
        if setup::step_block(step, &self.draft).is_some() {
            return;
        }
        match step.next() {
            Some(next) => self.set_mode(Mode::Wizard(next), cx),
            None => self.save(true, cx),
        }
    }

    pub fn wizard_back(&mut self, cx: &mut Context<Self>) {
        if let Mode::Wizard(step) = self.mode
            && let Some(prev) = step.prev()
        {
            self.set_mode(Mode::Wizard(prev), cx);
        }
    }

    /// Leave the wizard with the default settings.
    pub fn wizard_skip(&mut self, cx: &mut Context<Self>) {
        self.draft = Config::default();
        self.sync_inputs = true;
        self.save(true, cx);
    }

    pub(super) fn render_wizard(
        &mut self,
        step: Step,
        look: &Look,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let header = h_flex()
            .w(size::SETUP_W)
            .gap(space::MD)
            .child(super::super::app::brand_mark())
            .child(
                div()
                    .flex_1()
                    .text_size(text::TITLE)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(look.c(|p| p.text))
                    .child("Set up Revry"),
            )
            .child(
                Button::new("wizard-skip")
                    .small()
                    .ghost()
                    .label("Skip setup")
                    .tooltip("Use the default settings. Change them later in Settings.")
                    .on_click(cx.listener(|this, _, _, cx| this.wizard_skip(cx))),
            );
        let progress = h_flex()
            .id("wizard-steps")
            .w(size::SETUP_W)
            .gap(space::SM)
            .children(Step::ALL.into_iter().map(|s| {
                let reached = s.index() <= step.index();
                let current = s == step;
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(space::XS)
                    .child(div().h(size::STEP_LINE).w_full().bg(if reached {
                        look.c(|p| p.text)
                    } else {
                        look.c(|p| p.border)
                    }))
                    .child(
                        h_flex()
                            .gap(space::XS)
                            .text_size(text::DETAIL)
                            .text_color(if current {
                                look.c(|p| p.text)
                            } else {
                                look.c(|p| p.text_muted)
                            })
                            .child(
                                div()
                                    .font_family(look.mono_font())
                                    .child(format!("{}", s.index() + 1)),
                            )
                            .child(div().min_w_0().truncate().child(s.title())),
                    )
            }));
        let (lead, rows): (&str, Vec<AnyElement>) = match step {
            Step::Capture => (
                "Choose what Revry keeps in the replay buffer. You can change it later in \
                 Settings.",
                self.capture_rows(true, look, cx),
            ),
            Step::Audio => (
                "Revry can keep each kind of sound on its own track, so a loud call does \
                 not ruin a clip.",
                self.audio_rows(look, cx),
            ),
            Step::Gpu => {
                let in_use = setup::is_recommended(Category::Recording, &self.draft);
                let button = recommended_button(
                    "use-recommended",
                    "Use recommended",
                    "Record with the tuned defaults for this GPU",
                    false,
                    look,
                    cx,
                )
                .on_click(
                    cx.listener(|this, _, _, cx| this.reset_recommended(Category::Recording, cx)),
                );
                let control = h_flex().gap(space::MD).child(button).child(note(
                    if in_use {
                        "In use: the defaults for this GPU."
                    } else {
                        "You changed the recording values."
                    },
                    look,
                ));
                (
                    "Revry has tuned defaults for each GPU family: codec, quality, frame rate \
                     and buffer length.",
                    vec![
                        field_row("Detected GPU", None, self.gpu_panel(look), look)
                            .into_any_element(),
                        field_row("Profile", None, control, look).into_any_element(),
                        self.folder_row(look, cx),
                    ],
                )
            }
            Step::Keys => (
                "Press the save key in a game to keep the last moments. A short sound tells \
                 you the clip is saved.",
                self.key_rows(look, cx),
            ),
            Step::Cloud => (
                "Optional. Upload clips to your own cloud drive or home NAS. Clips always \
                 stay on this PC too.",
                vec![self.cloud.clone().into_any_element()],
            ),
            Step::Updates => (
                "Revry can look for a new version on GitHub. It sends no data about you or \
                 your clips. You can change this later in Settings, About.",
                self.update_mode_rows(look, cx),
            ),
        };
        let body = v_flex()
            .id(("wizard-card", step.index()))
            .size_full()
            .gap(space::SM)
            .child(
                div()
                    .text_size(text::TITLE)
                    .text_color(look.c(|p| p.text))
                    .child(step.title()),
            )
            .child(
                div()
                    .pb(space::SM)
                    .text_size(text::BODY)
                    .text_color(look.c(|p| p.text_muted))
                    .child(lead),
            )
            .children(rows)
            .test_support();
        let card = div()
            .id("wizard-body")
            .w(size::SETUP_W)
            .h(size::SETUP_BODY_H)
            .p(space::XL)
            .overflow_y_scroll()
            .bg(look.c(|p| p.panel))
            .border_1()
            .border_color(look.c(|p| p.border))
            .rounded(size::RADIUS_LG)
            .child(reveal(body, ("wizard-page", self.page_seq), cx));
        let block = setup::step_block(step, &self.draft);
        let next_label = if step.is_last() { "Finish" } else { "Next" };
        let next_tip = match (block, step.is_last()) {
            (Some(reason), _) => format!("{next_label}. {reason}"),
            (None, true) => "Save the settings and start the replay buffer".into(),
            (None, false) => format!("Next: {}", step.next().map_or("", Step::title)),
        };
        let footer = h_flex()
            .w(size::SETUP_W)
            .gap(space::MD)
            .child(
                Button::new("wizard-back")
                    .small()
                    .outline()
                    .label("Back")
                    .tooltip(match step.prev() {
                        Some(prev) => format!("Back: {}", prev.title()),
                        None => "Back. This is the first step.".into(),
                    })
                    .disabled(step.prev().is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.wizard_back(cx))),
            )
            .child(div().flex_1())
            .when_some(self.save_error.clone(), |el, e| {
                el.child(
                    div()
                        .min_w_0()
                        .text_size(text::DETAIL)
                        .text_color(look.c(|p| p.danger_text))
                        .child(e),
                )
            })
            .child(
                div()
                    .id("wizard-count")
                    .font_family(look.mono_font())
                    .text_size(text::DETAIL)
                    .text_color(look.c(|p| p.text_muted))
                    .child(format!("{} / {}", step.index() + 1, Step::ALL.len()))
                    .test_support(),
            )
            .child(
                Button::new("wizard-next")
                    .small()
                    .primary()
                    .label(next_label)
                    .tooltip(next_tip)
                    .disabled(block.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.wizard_next(cx))),
            );
        v_flex()
            .id("wizard")
            .size_full()
            .items_center()
            .justify_center()
            .gap(space::LG)
            .p(space::XL)
            .bg(look.c(|p| p.canvas))
            .child(header)
            .child(progress)
            .child(card)
            .child(footer)
            .test_support()
    }
}
