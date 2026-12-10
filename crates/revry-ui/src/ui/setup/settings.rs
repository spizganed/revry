//! The settings page: a category list and three tiers in each category
//! (spec section 3.4): the Recommended reset, the simple controls and the
//! Advanced drawer. A save bar at the bottom writes `config.toml`.

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::input::Input;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use revry_audio::RoutingRules;
use revry_core::profile::Vendor;

use super::{Mode, Num, Setup, SetupEvent};
use crate::setup::{self, BUFFER_CHOICES, Category, FPS_CHOICES, Quality};
use crate::tokens::{Look, ThemeName, TypePreset, size, space, text};
use crate::ui::stage::reveal;
use crate::ui::widgets::{Segment, error_line, field_row, note, recommended_button, segmented};
use crate::update::{self, UpdateState};

/// The links of the About page: label and address.
pub const LINKS: [(&str, &str); 4] = [
    ("GitHub", "https://github.com/spizganed/revry"),
    ("Releases", "https://github.com/spizganed/revry/releases"),
    (
        "Report a bug",
        "https://github.com/spizganed/revry/issues/new/choose",
    ),
    ("Support on Ko-fi", "https://ko-fi.com/spizganed"),
];

/// How many characters of the release notes the pages show.
pub(super) const NOTES_MAX: usize = 600;

/// Generations with an AV1 encoder.
const AV1_GENERATIONS: [&str; 3] = ["ada", "rdna3", "rdna4"];

fn seconds_label(s: u32) -> String {
    if s >= 60 && s.is_multiple_of(60) {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

impl Setup {
    fn category_lead(category: Category) -> &'static str {
        match category {
            Category::Recording => {
                "How the replay buffer encodes. The GPU profile sets the defaults."
            }
            Category::Capture => "What Revry keeps in the replay buffer, and when.",
            Category::Audio => "How app sound splits into the tracks of a clip.",
            Category::Saving => "Where clips go, their format, and how you save one.",
            Category::Cloud => "Upload clips to your own cloud drive or home NAS.",
            Category::Appearance => "Theme and type. They change at once and stay on this PC.",
            Category::About => "The version, the links and the updates.",
        }
    }

    fn recording_rows(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let profile = self.recommended().map(|p| p.recommended.clone());
        let base_buffer = profile.as_ref().map_or(60, |r| r.buffer_seconds);
        let base_fps = profile.as_ref().map_or(60, |r| r.fps);
        let base_quality = setup::base_quality(self.recommended());
        let buffer = self.draft.buffer_seconds.unwrap_or(base_buffer);
        let fps = self.draft.encode.fps.unwrap_or(base_fps);
        let buffer_custom = self.custom_buffer || !BUFFER_CHOICES.contains(&buffer);
        let fps_custom = self.custom_fps || !FPS_CHOICES.contains(&fps);
        let entity = cx.entity();
        let mut buffer_segments: Vec<Segment> = BUFFER_CHOICES
            .iter()
            .map(|s| {
                Segment::new(
                    seconds_label(*s),
                    format!("Keep the last {}", seconds_label(*s)),
                )
            })
            .collect();
        buffer_segments.push(Segment::new("Custom", "Type a length from 5 s to 30 min"));
        let buffer_control = segmented(
            "buffer",
            buffer_segments,
            if buffer_custom {
                Some(BUFFER_CHOICES.len())
            } else {
                BUFFER_CHOICES.iter().position(|s| *s == buffer)
            },
            size::SEGMENT_MID_W,
            look,
            move |ix, window, cx| {
                entity.update(cx, |this, cx| match BUFFER_CHOICES.get(ix) {
                    Some(&s) => {
                        this.leave_custom(Num::Buffer);
                        this.edit(cx, |c| c.buffer_seconds = (s != base_buffer).then_some(s))
                    }
                    None => this.pick_custom(Num::Buffer, buffer, window, cx),
                });
            },
        );
        let entity = cx.entity();
        let mut fps_segments: Vec<Segment> = FPS_CHOICES
            .iter()
            .map(|f| Segment::new(format!("{f}"), format!("Record at {f} frames per second")))
            .collect();
        fps_segments.push(Segment::new("Custom", "Type a rate from 1 to 240 fps"));
        let fps_control = segmented(
            "fps",
            fps_segments,
            if fps_custom {
                Some(FPS_CHOICES.len())
            } else {
                FPS_CHOICES.iter().position(|f| *f == fps)
            },
            size::SEGMENT_MID_W,
            look,
            move |ix, window, cx| {
                entity.update(cx, |this, cx| match FPS_CHOICES.get(ix) {
                    Some(&f) => {
                        this.leave_custom(Num::Fps);
                        this.edit(cx, |c| c.encode.fps = (f != base_fps).then_some(f))
                    }
                    None => this.pick_custom(Num::Fps, fps, window, cx),
                });
            },
        );
        let entity = cx.entity();
        let quality = Quality::of(self.draft.encode.quality, base_quality);
        let quality_control = segmented(
            "quality",
            vec![
                Segment::new("High", "Better picture, bigger files"),
                Segment::new("Balanced", "The GPU profile value"),
                Segment::new("Small", "Smaller files, softer picture"),
            ],
            quality.map(|q| q as usize),
            size::SEGMENT_WIDE_W,
            look,
            move |ix, _, cx| {
                let v = Quality::ALL[ix].value(base_quality);
                entity.update(cx, |this, cx| this.edit(cx, |c| c.encode.quality = v));
            },
        );
        let buffer_hint: SharedString =
            match setup::video_bitrate_kbps(self.recommended(), &self.draft.encode) {
                Some(kbps) => format!(
                    "The buffer lives in RAM. {}",
                    setup::buffer_ram_text(kbps, buffer)
                ),
                None => "The buffer lives in RAM. Longer needs more memory.".to_string(),
            }
            .into();
        let quality_hint: SharedString = match (quality, self.draft.encode.quality) {
            (None, Some(v)) => format!("Now a custom value, {v}. See Advanced.").into(),
            _ => format!("Balanced is {base_quality} for this GPU. Lower is better.").into(),
        };
        vec![
            field_row(
                "Replay length",
                Some(buffer_hint),
                v_flex()
                    .gap(space::SM)
                    .child(buffer_control)
                    .when(buffer_custom, |el| {
                        el.child(self.num_input(Num::Buffer, "s, or m:ss", None, look))
                    }),
                look,
            )
            .into_any_element(),
            field_row(
                "Frame rate",
                Some("Match your game or monitor.".into()),
                v_flex()
                    .gap(space::SM)
                    .child(fps_control)
                    .when(fps_custom, |el| {
                        el.child(self.num_input(Num::Fps, "fps", None, look))
                    }),
                look,
            )
            .into_any_element(),
            field_row("Quality", Some(quality_hint), quality_control, look).into_any_element(),
            field_row("GPU", None, self.gpu_panel(look), look).into_any_element(),
        ]
    }

    /// A number field with its unit and, after the user left it, its error.
    fn num_input(
        &self,
        num: Num,
        unit: &'static str,
        disabled: Option<&'static str>,
        look: &Look,
    ) -> AnyElement {
        let Some((_, field)) = self.inputs.nums.iter().find(|(n, _)| *n == num) else {
            return div().into_any_element();
        };
        v_flex()
            .gap(space::XS)
            .child(
                h_flex()
                    .gap(space::SM)
                    .child(
                        div().w(size::NUMBER_W).child(
                            Input::new(&field.input)
                                .id(("num-input", num as usize))
                                .small()
                                .disabled(disabled.is_some()),
                        ),
                    )
                    .child(note(unit, look)),
            )
            .when(field.shown, |el| {
                el.children(
                    field
                        .error
                        .clone()
                        .map(|e| error_line(("num-error", num as usize), e, look).test_support()),
                )
            })
            .into_any_element()
    }

    fn num_row(
        &self,
        num: Num,
        title: &'static str,
        unit: &'static str,
        hint: String,
        disabled: Option<&'static str>,
        look: &Look,
    ) -> AnyElement {
        let hint = match disabled {
            Some(reason) => format!("{hint} {reason}"),
            None => hint,
        };
        let control = self.num_input(num, unit, disabled, look);
        field_row(title, Some(hint.into()), control, look).into_any_element()
    }

    fn recording_advanced(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let profile = self.recommended().map(|p| p.recommended.clone());
        let generation = self
            .recommended()
            .map(|p| p.architecture.generation.clone())
            .unwrap_or_default();
        let vendor = match &self.gpu {
            super::Gpu::Ready(r) => r.vendor,
            _ => None,
        };
        let codec = self
            .draft
            .encode
            .codec
            .clone()
            .or_else(|| profile.as_ref().map(|r| r.codec.clone()))
            .unwrap_or_else(|| "hevc".into());
        let rc = self
            .draft
            .encode
            .rate_control
            .clone()
            .or_else(|| profile.as_ref().map(|r| r.rate_control.clone()))
            .unwrap_or_else(|| "cqp".into());
        let no_av1 = !generation.is_empty() && !AV1_GENERATIONS.contains(&generation.as_str());
        let entity = cx.entity();
        let profile_codec = profile.as_ref().map(|r| r.codec.clone());
        let codec_control = segmented(
            "codec",
            setup::CODECS
                .iter()
                .map(|(v, l)| {
                    Segment::new(*l, format!("Encode with {l}")).disabled_because(
                        (*v == "av1" && no_av1).then_some(
                            "This GPU has no AV1 encoder; Revry would fall back to HEVC",
                        ),
                    )
                })
                .collect(),
            setup::CODECS
                .iter()
                .position(|(v, _)| v.eq_ignore_ascii_case(&codec)),
            size::SEGMENT_WIDE_W,
            look,
            move |ix, _, cx| {
                let v = setup::CODECS[ix].0.to_string();
                let keep = profile_codec.as_deref() == Some(v.as_str());
                entity.update(cx, |this, cx| {
                    this.edit(cx, |c| c.encode.codec = (!keep).then_some(v))
                });
            },
        );
        let entity = cx.entity();
        let profile_rc = profile.as_ref().map(|r| r.rate_control.clone());
        let rc_control = segmented(
            "rate-control",
            vec![
                Segment::new("CQP", "Constant quality: the size follows the picture"),
                Segment::new("VBR", "Variable bitrate around a target"),
                Segment::new("CBR", "Constant bitrate: steady size"),
            ],
            setup::RATE_CONTROLS
                .iter()
                .position(|(v, _)| v.eq_ignore_ascii_case(&rc)),
            size::SEGMENT_W,
            look,
            move |ix, _, cx| {
                let v = setup::RATE_CONTROLS[ix].0.to_string();
                let keep = profile_rc.as_deref() == Some(v.as_str());
                entity.update(cx, |this, cx| {
                    this.edit(cx, |c| c.encode.rate_control = (!keep).then_some(v))
                });
            },
        );
        let nvenc = matches!(vendor, Some(Vendor::Nvidia) | None);
        let preset = self
            .draft
            .encode
            .preset
            .clone()
            .or_else(|| profile.as_ref().and_then(|r| r.nvenc_preset.clone()));
        let entity = cx.entity();
        let profile_preset = profile.as_ref().and_then(|r| r.nvenc_preset.clone());
        let preset_control = segmented(
            "nvenc-preset",
            setup::NVENC_PRESETS
                .iter()
                .map(|p| {
                    Segment::new(*p, format!("NVENC preset {p}: higher is slower and better"))
                        .disabled_because((!nvenc).then_some("VA-API has no presets"))
                })
                .collect(),
            setup::NVENC_PRESETS
                .iter()
                .position(|p| preset.as_deref() == Some(*p)),
            size::SEGMENT_W,
            look,
            move |ix, _, cx| {
                let v = setup::NVENC_PRESETS[ix].to_string();
                let keep = profile_preset.as_deref() == Some(v.as_str());
                entity.update(cx, |this, cx| {
                    this.edit(cx, |c| c.encode.preset = (!keep).then_some(v))
                });
            },
        );
        let profile_value = |v: Option<u32>| v.map_or("no value".to_string(), |v| v.to_string());
        let r = profile.as_ref();
        vec![
            field_row(
                "Codec",
                Some("HEVC is the safe default.".into()),
                codec_control,
                look,
            )
            .into_any_element(),
            field_row("Rate control", None, rc_control, look).into_any_element(),
            self.num_row(
                Num::Quality,
                "Quality value",
                "QP",
                format!(
                    "CQP value or VBR target. Profile: {}.",
                    profile_value(r.and_then(|r| r.cqp_value.or(r.target_quality)))
                ),
                None,
                look,
            ),
            self.num_row(
                Num::Bitrate,
                "Bitrate",
                "kbit/s",
                format!(
                    "VBR and CBR only. Profile: {}.",
                    profile_value(r.and_then(|r| r.average_bitrate).filter(|b| *b > 0))
                ),
                rc.eq_ignore_ascii_case("cqp")
                    .then_some("CQP does not use it."),
                look,
            ),
            field_row(
                "NVENC preset",
                Some(if nvenc {
                    "p1 is the fastest, p7 the best.".into()
                } else {
                    "VA-API has no presets.".into()
                }),
                preset_control,
                look,
            )
            .into_any_element(),
            self.num_row(
                Num::BFrames,
                "B-frames",
                "frames",
                format!(
                    "Revry keeps it within what the GPU supports. Profile: {}.",
                    r.map_or("2".into(), |r| r.b_frames.to_string())
                ),
                None,
                look,
            ),
            self.num_row(
                Num::Gop,
                "Keyframe interval",
                "s",
                format!(
                    "Shorter makes trims more exact, files bigger. Profile: {} s.",
                    r.map_or("2".into(), |r| r.keyframe_interval_sec.to_string())
                ),
                None,
                look,
            ),
            note(
                "An empty field uses the profile value. The replay buffer always lives in RAM.",
                look,
            )
            .into_any_element(),
        ]
    }

    fn audio_advanced(&self, look: &Look) -> Vec<AnyElement> {
        let rules = RoutingRules::default();
        let list = |names: &[String]| {
            div()
                .font_family(look.mono_font())
                .text_size(text::DETAIL)
                .text_color(look.c(|p| p.text_muted))
                .child(names.join(", "))
        };
        vec![
            field_row(
                "Game",
                Some("Track 1".into()),
                note("The app in focus, when no rule below matches it.", look),
                look,
            )
            .into_any_element(),
            field_row("Comms", Some("Track 2".into()), list(&rules.comms), look).into_any_element(),
            field_row(
                "Mic",
                Some("Track 3".into()),
                note("Your default microphone.", look),
                look,
            )
            .into_any_element(),
            field_row(
                "Background",
                Some("Track 4".into()),
                list(&rules.background),
                look,
            )
            .into_any_element(),
            note(
                "These are the built-in routing rules. Turn Split tracks off to put every app \
                 into Game.",
                look,
            )
            .into_any_element(),
        ]
    }

    fn saving_advanced(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let notify = self.draft.notify;
        let evdev = self.draft.hotkey.evdev;
        vec![
            field_row(
                "Notification",
                Some("A desktop notification with the file name.".into()),
                Switch::new("notify")
                    .checked(notify)
                    .label(if notify { "On" } else { "Off" })
                    .tooltip("Show a notification when a clip is saved")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.edit(cx, |c| c.notify = on);
                    })),
                look,
            )
            .into_any_element(),
            field_row(
                "Input devices",
                Some(
                    "Read the key from /dev/input when the desktop cannot bind it. You must be \
                     in the input group."
                        .into(),
                ),
                Switch::new("evdev")
                    .checked(evdev)
                    .label(if evdev { "On" } else { "Off" })
                    .tooltip("Read the save key from the input devices")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.edit(cx, |c| c.hotkey.evdev = on);
                    })),
                look,
            )
            .into_any_element(),
        ]
    }

    fn appearance_rows(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (theme, preset) = self.look;
        let entity = cx.entity();
        let themes = segmented(
            "theme",
            ThemeName::ALL
                .iter()
                .map(|t| Segment::new(t.label(), format!("Use the {} theme", t.label())))
                .collect(),
            ThemeName::ALL.iter().position(|t| *t == theme),
            size::THEME_W,
            look,
            move |ix, _, cx| {
                entity.update(cx, |_, cx| {
                    cx.emit(SetupEvent::Look(Some(ThemeName::ALL[ix]), None))
                });
            },
        );
        let entity = cx.entity();
        let presets = segmented(
            "type-preset",
            TypePreset::ALL
                .iter()
                .map(|p| Segment::new(p.label(), format!("Use {}", p.label())))
                .collect(),
            TypePreset::ALL.iter().position(|p| *p == preset),
            size::PRESET_W,
            look,
            move |ix, _, cx| {
                entity.update(cx, |_, cx| {
                    cx.emit(SetupEvent::Look(None, Some(TypePreset::ALL[ix])))
                });
            },
        );
        vec![
            field_row(
                "Theme",
                Some("OLED Pitch is pure black for OLED screens.".into()),
                themes,
                look,
            )
            .into_any_element(),
            field_row(
                "Type",
                Some("The mono face shows every number.".into()),
                presets,
                look,
            )
            .into_any_element(),
        ]
    }

    fn about_rows(&self, look: &Look, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let icon = gpui_kit::img(std::sync::Arc::new(gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Png,
            include_bytes!("../../../../../assets/icons/hicolor/128x128.png").to_vec(),
        )))
        .flex_shrink_0()
        .size(size::ABOUT_ICON);
        let identity = h_flex()
            .id("about-identity")
            .w_full()
            .gap(space::LG)
            .py(space::SM)
            .child(icon)
            .child(
                v_flex()
                    .gap(space::XXS)
                    .child(
                        div()
                            .text_size(text::TITLE)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(look.c(|p| p.text))
                            .child("Revry"),
                    )
                    .child(
                        div()
                            .id("about-version")
                            .font_family(look.mono_font())
                            .text_size(text::BODY)
                            .text_color(look.c(|p| p.text))
                            .child(format!("Version {}", update::VERSION))
                            .test_support(),
                    )
                    .child(note(
                        "Instant replay clips with hardware encoding on Linux.",
                        look,
                    ))
                    .child(note("MIT license", look)),
            );
        let links = h_flex()
            .id("about-links")
            .flex_wrap()
            .gap(space::SM)
            .children(LINKS.into_iter().enumerate().map(|(ix, (label, url))| {
                Button::new(("about-link", ix))
                    .small()
                    .outline()
                    .label(label)
                    .tooltip(url)
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(url)))
            }));
        let mut rows = vec![
            identity.into_any_element(),
            field_row("Links", None, links, look).into_any_element(),
            field_row("Version", None, self.update_status(look, cx), look).into_any_element(),
        ];
        rows.extend(self.update_mode_rows(look, cx));
        rows.push(
            field_row(
                "Credits",
                None,
                note(
                    "Built with FFmpeg, PipeWire, GPUI and gpui-kit. Cloud upload uses rclone.",
                    look,
                ),
                look,
            )
            .into_any_element(),
        );
        rows
    }

    /// The check result, the release notes and the update buttons.
    fn update_status(&self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let check = |label: &'static str, busy: bool, cx: &mut Context<Self>| {
            Button::new("check-update")
                .small()
                .outline()
                .label(label)
                .tooltip("Ask GitHub for the latest release")
                .disabled(busy)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(SetupEvent::CheckUpdate)))
        };
        let line = |text: String| {
            div()
                .id("update-status")
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text))
                .child(text)
                .test_support()
        };
        let busy = |text: String| {
            h_flex()
                .id("update-status")
                .gap(space::SM)
                .text_size(text::BODY)
                .text_color(look.c(|p| p.text))
                .child(Spinner::new().xsmall().color(look.c(|p| p.text_muted)))
                .child(text)
                .test_support()
        };
        let column = v_flex().w_full().gap(space::SM).items_start();
        match &self.update {
            UpdateState::Idle => {
                column
                    .child(line("Not checked yet.".into()))
                    .child(check("Check now", false, cx))
            }
            UpdateState::Checking => column
                .child(busy("Checking for updates...".into()))
                .child(check("Check now", true, cx)),
            UpdateState::UpToDate => column
                .child(line(format!(
                    "Revry {} is the latest version.",
                    update::VERSION
                )))
                .child(check("Check now", false, cx)),
            UpdateState::Available(release) => {
                let can = self.opts.install.can_self_update();
                let page = release.page.clone();
                column
                    .child(line(format!("Revry {} is available.", release.version)))
                    .child(
                        div()
                            .id("update-notes")
                            .text_size(text::DETAIL)
                            .text_color(look.c(|p| p.text_muted))
                            .child(update::plain_notes(&release.notes, NOTES_MAX)),
                    )
                    .children(self.opts.install.how_to_update().map(|how| note(how, look)))
                    .child(
                        h_flex()
                            .gap(space::SM)
                            .when(can, |el| {
                                el.child(
                                    Button::new("install-update")
                                        .small()
                                        .primary()
                                        .label("Install")
                                        .tooltip("Download, verify and install this version")
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.emit(SetupEvent::InstallUpdate)
                                        })),
                                )
                            })
                            .when(!page.is_empty(), |el| {
                                el.child(
                                    Button::new("release-page")
                                        .small()
                                        .outline()
                                        .label("Release page")
                                        .tooltip(page.clone())
                                        .on_click(
                                            cx.listener(move |_, _, _, cx| cx.open_url(&page)),
                                        ),
                                )
                            })
                            .child(check("Check now", false, cx)),
                    )
            }
            UpdateState::Installing(release) => column
                .child(busy(format!("Installing Revry {}...", release.version)))
                .child(check("Check now", true, cx)),
            UpdateState::Ready(version) => column
                .child(line(format!(
                    "Revry {version} is ready. Restart to use it."
                )))
                .child(
                    Button::new("restart-update")
                        .small()
                        .primary()
                        .label("Restart")
                        .tooltip("Close Revry and open the new version")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SetupEvent::Restart))),
                ),
            UpdateState::Failed(e) => column
                .child(error_line("update-status", e.clone(), look))
                .child(check("Check now", false, cx)),
        }
        .into_any_element()
    }

    pub(super) fn render_settings(
        &mut self,
        category: Category,
        look: &Look,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let header = h_flex()
            .id("settings-header")
            .flex_shrink_0()
            .h(size::BAR)
            .px(space::MD)
            .gap(space::MD)
            .bg(look.c(|p| p.panel))
            .border_b_1()
            .border_color(look.c(|p| p.border))
            .child(
                Button::new("settings-back")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .label("Clips")
                    .tooltip(if self.is_dirty() {
                        "Back to the clips (Esc). Your unsaved changes stay here."
                    } else {
                        "Back to the clips (Esc)"
                    })
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SetupEvent::Close))),
            )
            .child(
                div()
                    .text_size(text::TITLE)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(look.c(|p| p.text))
                    .child("Settings"),
            );
        let nav = v_flex()
            .id("settings-nav")
            .flex_shrink_0()
            .w(size::SETTINGS_NAV)
            .h_full()
            .p(space::SM)
            .gap(space::XXS)
            .bg(look.c(|p| p.panel))
            .border_r_1()
            .border_color(look.c(|p| p.border))
            .children(Category::ALL.iter().enumerate().map(|(ix, c)| {
                let selected = *c == category;
                let c = *c;
                Button::new(("settings-category", ix))
                    .small()
                    .ghost()
                    .w_full()
                    // The Button centres its label. A child that fills the
                    // button keeps the nav text at the leading edge.
                    .child(div().flex_1().child(c.label()))
                    .tooltip(Self::category_lead(c))
                    .selected(selected)
                    .when(selected, |b| b.bg(look.c(|p| p.selected)))
                    .text_color(if selected {
                        look.c(|p| p.text)
                    } else {
                        look.c(|p| p.text_muted)
                    })
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.set_mode(Mode::Settings(c), cx)),
                    )
            }))
            .child(div().flex_1())
            .child(
                Button::new("run-wizard")
                    .small()
                    .ghost()
                    .w_full()
                    .child(div().flex_1().child("Run setup again"))
                    .tooltip("Open the first-launch setup with your current settings")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SetupEvent::RunWizard))),
            );
        let recommended: Option<AnyElement> = match category {
            Category::Cloud | Category::About => None,
            Category::Appearance => {
                let already = self.look == (ThemeName::default(), TypePreset::default());
                Some(
                    recommended_button(
                        "recommended",
                        "Recommended",
                        "Studio Charcoal with Ubuntu and Cascadia Mono",
                        already,
                        look,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.reset_recommended(Category::Appearance, cx)
                    }))
                    .into_any_element(),
                )
            }
            c => {
                let already = setup::is_recommended(c, &self.draft);
                let tip = if c == Category::Recording {
                    "Load the defaults of this GPU profile"
                } else {
                    "Load the recommended values of this category"
                };
                Some(
                    recommended_button("recommended", "Recommended", tip, already, look, cx)
                        .on_click(cx.listener(move |this, _, _, cx| this.reset_recommended(c, cx)))
                        .into_any_element(),
                )
            }
        };
        let (rows, advanced): (Vec<AnyElement>, Vec<AnyElement>) = match category {
            Category::Recording => (
                self.recording_rows(look, cx),
                self.recording_advanced(look, cx),
            ),
            Category::Capture => (self.capture_rows(false, look, cx), Vec::new()),
            Category::Audio => (self.audio_rows(look, cx), self.audio_advanced(look)),
            Category::Saving => {
                let mut rows = vec![self.folder_row(look, cx), self.container_row(look, cx)];
                rows.extend(self.key_rows(look, cx));
                (rows, self.saving_advanced(look, cx))
            }
            Category::Cloud => (vec![self.cloud.clone().into_any_element()], Vec::new()),
            Category::Appearance => (self.appearance_rows(look, cx), Vec::new()),
            Category::About => (self.about_rows(look, cx), Vec::new()),
        };
        let open = self.advanced[category as usize];
        let drawer = (!advanced.is_empty()).then(|| {
            v_flex()
                .id("advanced")
                .pt(space::MD)
                .mt(space::SM)
                .border_t_1()
                .border_color(look.c(|p| p.border))
                .child(
                    Button::new("advanced-toggle")
                        .small()
                        .ghost()
                        .icon(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .label("Advanced")
                        .tooltip(if open {
                            "Hide the advanced controls"
                        } else {
                            "Show the advanced controls"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.advanced[category as usize] = !open;
                            cx.notify();
                        })),
                )
                .child(
                    Collapsible::new()
                        .motion_id(("advanced-drawer", category as usize))
                        .open(open)
                        .content(
                            v_flex()
                                .id("advanced-body")
                                .pl(space::LG)
                                .children(advanced)
                                .test_support(),
                        ),
                )
        });
        let page = v_flex()
            .id(("settings-page", category as usize))
            .w_full()
            .max_w(size::SETTINGS_W)
            .child(
                h_flex()
                    .items_start()
                    .gap(space::LG)
                    .pb(space::MD)
                    .mb(space::SM)
                    .border_b_1()
                    .border_color(look.c(|p| p.border))
                    .child(
                        v_flex()
                            .flex_1()
                            .gap(space::XXS)
                            .child(
                                div()
                                    .text_size(text::TITLE)
                                    .text_color(look.c(|p| p.text))
                                    .child(category.label()),
                            )
                            .child(note(Self::category_lead(category), look)),
                    )
                    .children(recommended),
            )
            .children(rows)
            .children(drawer)
            .test_support();
        let content = div()
            .id("settings-content")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .px(space::XXL)
            .py(space::XL)
            .child(reveal(page, ("settings-reveal", self.page_seq), cx));
        let dirty = self.is_dirty();
        let (status, status_color): (SharedString, _) = match (&self.save_error, &self.saved_note) {
            (Some(e), _) => (e.clone().into(), look.c(|p| p.danger_text)),
            (None, _) if dirty && self.daemon_running => (
                "Unsaved changes. Saving restarts the replay buffer.".into(),
                look.c(|p| p.text),
            ),
            (None, _) if dirty => ("Unsaved changes.".into(), look.c(|p| p.text)),
            (None, Some((_, note))) => (note.clone(), look.c(|p| p.text)),
            (None, None) => ("No unsaved changes.".into(), look.c(|p| p.text_muted)),
        };
        let footer = h_flex()
            .id("settings-footer")
            .flex_shrink_0()
            .h(size::BAR)
            .px(space::LG)
            .gap(space::MD)
            .bg(look.c(|p| p.panel))
            .border_t_1()
            .border_color(look.c(|p| p.border))
            .child(
                div()
                    .id("settings-status")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(text::DETAIL)
                    .text_color(status_color)
                    .child(status)
                    .test_support(),
            )
            .child(
                Button::new("settings-discard")
                    .small()
                    .outline()
                    .label("Discard")
                    .tooltip(if dirty {
                        "Drop the unsaved changes"
                    } else {
                        "Discard. Nothing changed."
                    })
                    .disabled(!dirty)
                    .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
            )
            .child(
                Button::new("settings-save")
                    .small()
                    .primary()
                    .label("Save")
                    .tooltip(if dirty {
                        "Write config.toml (Ctrl+S)"
                    } else {
                        "Save (Ctrl+S). Nothing changed."
                    })
                    .disabled(!dirty)
                    .on_click(cx.listener(|this, _, _, cx| this.save(false, cx))),
            );
        v_flex()
            .id("settings")
            .size_full()
            .bg(look.c(|p| p.canvas))
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(nav)
                    .child(content),
            )
            .child(footer)
            .test_support()
    }
}
