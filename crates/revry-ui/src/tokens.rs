//! Design tokens. This is the only module that holds colours, sizes,
//! type and durations. Screens read them from here and do not use literals.
//!
//! Visual identity: "Tactile Broadcast Hardware" (spec section 3.2). Flat
//! surfaces, 1 px hairline borders, no gradients, no glows, no shadows.
//! Signal Vermilion marks live recording and the playhead. Emerald marks
//! only "Recommended".

use std::time::Duration;

use gpui_kit::base::Spring;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Global, Hsla, Pixels, Rems, Rgba, Window, px, rems, rgb};
use serde::{Deserialize, Serialize};

/// The three built-in themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeName {
    OledPitch,
    #[default]
    StudioCharcoal,
    DaylightPaper,
}

impl ThemeName {
    pub const ALL: [Self; 3] = [Self::OledPitch, Self::StudioCharcoal, Self::DaylightPaper];

    pub fn label(self) -> &'static str {
        match self {
            Self::OledPitch => "OLED Pitch",
            Self::StudioCharcoal => "Studio Charcoal",
            Self::DaylightPaper => "Daylight Paper",
        }
    }

    pub fn is_dark(self) -> bool {
        !matches!(self, Self::DaylightPaper)
    }
}

/// The two type presets (spec section 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TypePreset {
    /// Ubuntu and Cascadia Mono.
    #[default]
    A,
    /// Inter and JetBrains Mono.
    B,
}

impl TypePreset {
    pub const ALL: [Self; 2] = [Self::A, Self::B];

    pub fn label(self) -> &'static str {
        match self {
            Self::A => "Ubuntu + Cascadia Mono",
            Self::B => "Inter + JetBrains Mono",
        }
    }

    /// Font family for interface text.
    pub fn ui_family(self) -> &'static str {
        match self {
            Self::A => "Ubuntu",
            Self::B => "Inter",
        }
    }

    /// Font family for every number: timecodes, sizes, fps, bitrate.
    pub fn mono_family(self) -> &'static str {
        match self {
            Self::A => "Cascadia Mono",
            Self::B => "JetBrains Mono",
        }
    }
}

/// Colour roles of one theme. Values are sRGB `0xRRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// Window background.
    pub canvas: u32,
    /// Sidebar, bars and other panels.
    pub panel: u32,
    /// Hairline borders and separators.
    pub border: u32,
    /// Main text.
    pub text: u32,
    /// Secondary text: details, hints, labels.
    pub text_muted: u32,
    /// Row or control under the pointer.
    pub hover: u32,
    /// Row or control while it is pressed.
    pub pressed: u32,
    /// Selected row.
    pub selected: u32,
    /// Signal Vermilion fill: the REC dot, the playhead, trim handles.
    pub signal: u32,
    /// Vermilion for text. It is darker than `signal` in a light theme to
    /// keep 4.5:1 contrast.
    pub signal_text: u32,
    /// Emerald fill, only for "Recommended".
    pub recommended: u32,
    /// The Emerald fill under the pointer or pressed.
    pub recommended_hover: u32,
    /// Text on the Emerald fill. Dark in every theme, because white on
    /// Emerald is below 3:1.
    pub recommended_text: u32,
    /// Error text.
    pub danger_text: u32,
    /// Keyboard focus ring.
    pub focus: u32,
    /// Area behind the video picture.
    pub stage: u32,
    /// Tick marks of the scrub bar.
    pub tick: u32,
}

const SIGNAL_VERMILION: u32 = 0xFF453A;
const EMERALD: u32 = 0x22C55E;
const EMERALD_HOVER: u32 = 0x16A34A;
const EMERALD_TEXT: u32 = 0x052E16;

impl ThemeName {
    pub fn palette(self) -> Palette {
        match self {
            Self::OledPitch => Palette {
                canvas: 0x000000,
                panel: 0x0B0B0D,
                border: 0x1E1E22,
                text: 0xF4F4F5,
                text_muted: 0x9D9DA6,
                hover: 0x141417,
                pressed: 0x1A1A1E,
                selected: 0x1E1E23,
                signal: SIGNAL_VERMILION,
                signal_text: SIGNAL_VERMILION,
                recommended: EMERALD,
                recommended_hover: EMERALD_HOVER,
                recommended_text: EMERALD_TEXT,
                danger_text: 0xFF6B61,
                focus: 0xF4F4F5,
                stage: 0x000000,
                tick: 0x3A3A41,
            },
            Self::StudioCharcoal => Palette {
                canvas: 0x18191C,
                panel: 0x202225,
                border: 0x2E3136,
                text: 0xF2F3F5,
                text_muted: 0xA8ABB2,
                hover: 0x282A2E,
                pressed: 0x2E3035,
                selected: 0x32353B,
                signal: SIGNAL_VERMILION,
                signal_text: 0xFF7A70,
                recommended: EMERALD,
                recommended_hover: EMERALD_HOVER,
                recommended_text: EMERALD_TEXT,
                danger_text: 0xFF8A80,
                focus: 0xF2F3F5,
                stage: 0x000000,
                tick: 0x4A4E55,
            },
            Self::DaylightPaper => Palette {
                canvas: 0xF5F5F4,
                panel: 0xFFFFFF,
                border: 0xE4E4E7,
                text: 0x18181B,
                text_muted: 0x5B5B63,
                hover: 0xF2F2F3,
                pressed: 0xEAEAEC,
                selected: 0xE9E9EC,
                signal: SIGNAL_VERMILION,
                signal_text: 0xC4291F,
                recommended: EMERALD,
                recommended_hover: EMERALD_HOVER,
                recommended_text: EMERALD_TEXT,
                danger_text: 0xB42318,
                focus: 0x18181B,
                stage: 0x0B0B0D,
                tick: 0xC9C9CF,
            },
        }
    }
}

/// Convert a palette value to a GPUI colour.
pub fn color(value: u32) -> Hsla {
    let rgba: Rgba = rgb(value);
    rgba.into()
}

/// Spacing scale. It keeps the gpui-kit relationships (2, 4, 8, 12, 16,
/// 24, 32 px at a 16 px rem).
pub mod space {
    use super::{Rems, rems};
    pub const XXS: Rems = rems(0.125);
    pub const XS: Rems = rems(0.25);
    pub const SM: Rems = rems(0.5);
    pub const MD: Rems = rems(0.75);
    pub const LG: Rems = rems(1.0);
    pub const XL: Rems = rems(1.5);
    pub const XXL: Rems = rems(2.0);
}

/// Type sizes. At most two sizes in one area.
pub mod text {
    use super::{Rems, rems};
    /// Detail lines, hints, footer.
    pub const DETAIL: Rems = rems(0.75);
    /// Row titles, body text, buttons.
    pub const BODY: Rems = rems(0.875);
    /// Panel titles and empty-state headings.
    pub const TITLE: Rems = rems(1.0);
    /// The transport timecode readout.
    pub const READOUT: Rems = rems(1.125);
}

/// Fixed geometry.
pub mod size {
    use super::{Pixels, Rems, px, rems};
    /// Hairline border. A physical pixel width on purpose: it must stay
    /// 1 px at every zoom level.
    pub const HAIRLINE: Pixels = px(1.);
    /// Expanded sidebar.
    pub const SIDEBAR: Rems = rems(20.);
    /// The release notes in the update banner scroll past this height.
    pub const UPDATE_NOTES_H: Rems = rems(8.);
    /// Collapsed sidebar rail.
    pub const RAIL: Rems = rems(3.5);
    /// Smallest pointer target (32 px).
    pub const TARGET: Rems = rems(2.);
    /// Clip row height.
    pub const ROW: Rems = rems(3.75);
    /// Thumbnail size, 16:9.
    pub const THUMB_W: Rems = rems(5.0);
    pub const THUMB_H: Rems = rems(2.8125);
    /// Header, footer and transport bars.
    pub const BAR: Rems = rems(3.0);
    /// Brand mark in the header.
    pub const BRAND: Rems = rems(1.5);
    /// App icon on the About page.
    pub const ABOUT_ICON: Rems = rems(4.);
    /// Status dot.
    pub const DOT: Rems = rems(0.5);
    /// Scrub bar track and playhead.
    pub const TRACK: Rems = rems(0.25);
    pub const PLAYHEAD_W: Rems = rems(0.1875);
    /// The playhead line on the thumbnail strip. Thinner than the scrub
    /// bar playhead, so it does not cover the frames.
    pub const STRIP_PLAYHEAD_W: Pixels = px(2.);
    pub const SCRUB: Rems = rems(2.0);
    pub const TICK_MAJOR: Rems = rems(0.625);
    pub const TICK_MINOR: Rems = rems(0.3125);
    /// Width of the timecode readout, so the scrub bar does not move.
    pub const READOUT_W: Rems = rems(14.);
    /// Empty-state text column.
    pub const MESSAGE_W: Rems = rems(24.);
    /// Corner radius of controls and thumbnails.
    pub const RADIUS: Pixels = px(4.);
    /// Corner radius of popups.
    pub const RADIUS_LG: Pixels = px(6.);
    /// Focus ring width.
    pub const FOCUS: Pixels = px(2.);
    /// Smallest window.
    pub const WINDOW_MIN_W: Pixels = px(900.);
    pub const WINDOW_MIN_H: Pixels = px(560.);
    pub const WINDOW_W: Pixels = px(1280.);
    pub const WINDOW_H: Pixels = px(800.);
    /// Thumbnail file size in pixels (2x the row size at 16 px rem).
    pub const THUMB_PX: (u32, u32) = (160, 90);
    /// Editor deck body under the tab bar. It holds 4 audio lanes (the
    /// spec lists 4 apps) without a scroll.
    pub const DECK_BODY: Rems = rems(8.5);
    /// Time ruler above the timeline strip.
    pub const RULER: Rems = rems(1.25);
    /// Timeline thumbnail strip.
    pub const STRIP: Rems = rems(4.5);
    /// Width of a trim handle.
    pub const HANDLE_W: Rems = rems(0.75);
    /// Grip line inside a trim handle.
    pub const GRIP_H: Rems = rems(1.25);
    /// Top and bottom edge of the selected range.
    pub const RANGE_EDGE: Pixels = px(2.);
    /// Pointer distance that grabs a trim handle.
    pub const HANDLE_HIT: Pixels = px(10.);
    /// Frames made for the timeline strip and their file size in pixels.
    pub const STRIP_COUNT: usize = 24;
    pub const STRIP_PX: (u32, u32) = (160, 90);
    /// Audio lane row.
    pub const LANE: Rems = rems(2.);
    /// Volume slider and its readout.
    pub const SLIDER_W: Rems = rems(14.);
    pub const PERCENT_W: Rems = rems(3.5);
    /// Width of one deck tab. The tabs have one width, so the sliding
    /// underline only moves and does not change its width.
    pub const TAB_W: Rems = rems(7.5);
    /// Width of one segment of a segmented control (the format switch).
    pub const SEGMENT_W: Rems = rems(3.);
    /// Height of a segmented control.
    pub const SEGMENT_H: Rems = rems(1.75);
    /// Height of the underline of the selected deck tab.
    pub const TAB_LINE: Pixels = px(2.);
    /// Icon in an icon button.
    pub const ICON: Rems = rems(1.);
    /// Save progress bar.
    pub const PROGRESS_W: Rems = rems(6.);
    pub const PROGRESS_H: Rems = rems(0.25);
    /// Snackbar and popover widths.
    pub const SNACK_W: Rems = rems(36.);
    pub const POPOVER_W: Rems = rems(19.);
    /// The list of running apps scrolls above this height.
    pub const PICKER_H: Rems = rems(18.);
    /// Number field of the custom Shrink size.
    pub const NUMBER_W: Rems = rems(5.);
    /// Width of the wizard card.
    pub const SETUP_W: Rems = rems(44.);
    /// Height of the wizard card body, so Back and Next do not move
    /// between steps.
    pub const SETUP_BODY_H: Rems = rems(24.);
    /// Category list of the settings page.
    pub const SETTINGS_NAV: Rems = rems(14.);
    /// Widest settings content column.
    pub const SETTINGS_W: Rems = rems(46.);
    /// Label column of a settings row.
    pub const LABEL_W: Rems = rems(11.);
    /// Text field of a settings row (folder, host, app name).
    pub const FIELD_W: Rems = rems(20.);
    /// A segment with a longer label (durations, quality, providers).
    pub const SEGMENT_WIDE_W: Rems = rems(5.5);
    /// A segment of the clip sort control in the sidebar.
    pub const SORT_W: Rems = rems(4.25);
    /// A segment of the replay length and frame rate controls ("Custom").
    pub const SEGMENT_MID_W: Rems = rems(4.5);
    /// A provider segment of the cloud panel ("Google Drive").
    pub const PROVIDER_W: Rems = rems(6.5);
    /// A theme segment of Appearance ("Studio Charcoal").
    pub const THEME_W: Rems = rems(9.);
    /// A type preset segment of Appearance ("Ubuntu + Cascadia Mono").
    pub const PRESET_W: Rems = rems(13.);
    /// Label column inside the cloud panel.
    pub const NAS_LABEL_W: Rems = rems(6.);
    /// Height of the step progress marks of the wizard.
    pub const STEP_LINE: Pixels = px(2.);
    /// Largest decoded picture. The decoder scales to the picture size on
    /// screen and never above this.
    pub const PICTURE_MAX_PX: (u32, u32) = (3840, 2160);
}

/// Opacity of the layer that dims the timeline outside the trim range.
pub const DIM_OUTSIDE: f32 = 0.72;
/// Opacity of a trim handle under the pointer.
pub const HANDLE_HOVER: f32 = 0.8;
/// A success snackbar hides after this time. An error stays until closed.
pub const SNACK_HIDE: Duration = Duration::from_secs(8);

/// Motion roles. Each state change uses one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    /// Hover and press feedback.
    Press,
    /// Sidebar collapse and expand.
    Panel,
    /// A late image (thumbnail, first video frame) appears.
    Reveal,
    /// Looping indicator (spinner, REC pulse).
    Pulse,
    /// A selection mark moves to the new choice: the deck tab underline
    /// and the thumb of a segmented control. A spring.
    Slide,
}

impl Motion {
    fn base(self) -> Duration {
        match self {
            Self::Press => Duration::from_millis(90),
            Self::Panel => Duration::from_millis(180),
            Self::Reveal => Duration::from_millis(140),
            Self::Pulse => Duration::from_millis(1600),
            Self::Slide => Duration::from_millis(220),
        }
    }

    /// Duration of the role. Reduced motion gives zero for movement roles.
    /// A reveal stays a short fade, because a fade does not move content.
    pub fn duration(self, reduce: bool) -> Duration {
        match (self, reduce) {
            (Self::Panel | Self::Press | Self::Pulse | Self::Slide, true) => Duration::ZERO,
            _ => self.base(),
        }
    }

    /// The spring of the Slide role, for a value from 0 to 1. GPUI settles
    /// a spring at once with reduced motion.
    pub fn slide_spring() -> Spring {
        Spring::new(Self::Slide.base())
            .with_damping(SLIDE_DAMPING)
            .with_epsilon(SLIDE_EPSILON)
    }

    /// Ease-out cubic for enter and move roles.
    pub fn ease(t: f32) -> f32 {
        1.0 - (1.0 - t).powi(3)
    }
}

/// Damping ratio of the Slide spring. Below 1, so the mark overshoots a
/// little and settles.
const SLIDE_DAMPING: f32 = 0.8;
/// The Slide spring stops when it is this near to its target (a fraction
/// of the control width).
const SLIDE_EPSILON: f32 = 0.001;

/// Time after which an action shows progress.
pub const PROGRESS_DELAY: Duration = Duration::from_millis(300);
/// Redraw interval while a Save or Shrink runs.
pub const PROGRESS_TICK: Duration = Duration::from_millis(100);
/// Daemon status poll interval.
pub const STATUS_POLL: Duration = Duration::from_millis(1000);
/// How long the UI waits for a started daemon before it reports an error.
pub const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(6);

/// The active look: theme and type preset. A GPUI global.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub theme: ThemeName,
    pub preset: TypePreset,
    pub palette: Palette,
}

impl Global for Look {}

impl Look {
    pub fn new(theme: ThemeName, preset: TypePreset) -> Self {
        Self {
            theme,
            preset,
            palette: theme.palette(),
        }
    }

    pub fn global(cx: &App) -> &Look {
        cx.global::<Look>()
    }

    pub fn c(&self, value: fn(&Palette) -> u32) -> Hsla {
        color(value(&self.palette))
    }

    pub fn ui_font(&self) -> &'static str {
        self.preset.ui_family()
    }

    pub fn mono_font(&self) -> &'static str {
        self.preset.mono_family()
    }

    /// Install the look: the global, and the projection into the gpui-kit
    /// theme, so its components (buttons, menus, tooltips) match.
    pub fn apply(self, window: Option<&mut Window>, cx: &mut App) {
        cx.set_global(self);
        let mode = if self.theme.is_dark() {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        Theme::change(mode, window, cx);
        let p = self.palette;
        Theme::update(cx, |t| {
            let c = &mut t.colors;
            c.background = color(p.canvas);
            c.foreground = color(p.text);
            c.border = color(p.border);
            c.input = color(p.border);
            c.ring = color(p.focus);
            c.muted = color(p.hover);
            c.muted_foreground = color(p.text_muted);
            c.accent = color(p.hover);
            c.accent_foreground = color(p.text);
            c.popover = color(p.panel);
            c.popover_foreground = color(p.text);
            c.sidebar = color(p.panel);
            c.sidebar_foreground = color(p.text);
            c.sidebar_border = color(p.border);
            c.sidebar_accent = color(p.hover);
            c.sidebar_accent_foreground = color(p.text);
            c.sidebar_primary = color(p.text);
            c.sidebar_primary_foreground = color(p.panel);
            // Primary is neutral and high contrast. Vermilion is kept for
            // live state and the deck.
            c.primary = color(p.text);
            c.primary_hover = color(p.text_muted);
            c.primary_active = color(p.text_muted);
            c.primary_foreground = color(p.canvas);
            c.secondary = color(p.panel);
            c.secondary_hover = color(p.hover);
            c.secondary_active = color(p.pressed);
            c.secondary_foreground = color(p.text);
            c.list = color(p.panel);
            c.list_hover = color(p.hover);
            c.list_active = color(p.selected);
            c.list_active_border = color(p.selected);
            c.danger = color(p.danger_text);
            c.success = color(p.recommended);
            c.skeleton = color(p.hover);
            c.scrollbar = color(p.panel).opacity(0.0);
            c.scrollbar_thumb = color(p.tick);
            c.scrollbar_thumb_hover = color(p.text_muted);
            c.selection = color(p.signal).opacity(0.3);
            c.caret = color(p.text);
            t.font_family = self.preset.ui_family().into();
            t.mono_font_family = self.preset.mono_family().into();
            t.radius = size::RADIUS;
            t.radius_lg = size::RADIUS_LG;
            t.shadow = false;
        });
    }
}

/// WCAG 2 relative luminance of an sRGB value.
pub fn luminance(value: u32) -> f64 {
    let channel = |shift: u32| {
        let c = f64::from((value >> shift) & 0xFF) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

/// WCAG 2 contrast ratio of two sRGB values.
pub fn contrast(a: u32, b: u32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_contrast_is_at_least_4_5_in_every_theme() {
        for theme in ThemeName::ALL {
            let p = theme.palette();
            for (bg_name, bg) in [
                ("canvas", p.canvas),
                ("panel", p.panel),
                ("hover", p.hover),
                ("selected", p.selected),
            ] {
                for (fg_name, fg) in [
                    ("text", p.text),
                    ("text_muted", p.text_muted),
                    ("signal_text", p.signal_text),
                    ("danger_text", p.danger_text),
                ] {
                    let ratio = contrast(fg, bg);
                    assert!(
                        ratio >= 4.5,
                        "{theme:?}: {fg_name} on {bg_name} is {ratio:.2}:1"
                    );
                }
            }
            // Text on the Recommended button, at rest and under the pointer.
            assert!(contrast(p.recommended_text, p.recommended) >= 4.5);
            assert!(contrast(p.recommended_text, p.recommended_hover) >= 4.5);
            // Text on the video stage (the stage overlay and messages).
            assert!(contrast(0xF4F4F5, p.stage) >= 4.5);
        }
    }

    #[test]
    fn signal_and_focus_are_visible_on_panels() {
        // 3:1 is the WCAG minimum for non-text marks.
        for theme in ThemeName::ALL {
            let p = theme.palette();
            assert!(contrast(p.signal, p.panel) >= 3.0, "{theme:?} signal");
            assert!(contrast(p.focus, p.panel) >= 3.0, "{theme:?} focus");
            assert!(contrast(p.signal, p.stage) >= 3.0, "{theme:?} handle");
            assert!(contrast(p.signal, p.canvas) >= 3.0, "{theme:?} playhead");
        }
    }

    #[test]
    fn spec_surfaces_are_exact() {
        let oled = ThemeName::OledPitch.palette();
        assert_eq!(
            (oled.canvas, oled.panel, oled.border),
            (0x000000, 0x0B0B0D, 0x1E1E22)
        );
        let charcoal = ThemeName::StudioCharcoal.palette();
        assert_eq!(
            (charcoal.canvas, charcoal.panel, charcoal.border),
            (0x18191C, 0x202225, 0x2E3136)
        );
        let paper = ThemeName::DaylightPaper.palette();
        assert_eq!(
            (paper.canvas, paper.panel, paper.border),
            (0xF5F5F4, 0xFFFFFF, 0xE4E4E7)
        );
        assert_eq!(ThemeName::default(), ThemeName::StudioCharcoal);
    }

    #[test]
    fn reduced_motion_stops_movement() {
        assert_eq!(Motion::Panel.duration(true), Duration::ZERO);
        assert!(Motion::Reveal.duration(true) > Duration::ZERO);
        assert!(Motion::Panel.duration(false) > Duration::ZERO);
        assert_eq!(Motion::Slide.duration(true), Duration::ZERO);
    }
}
