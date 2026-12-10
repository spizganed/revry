//! Global hotkeys.
//!
//! One backend runs for a session:
//! - Wayland: the `GlobalShortcuts` portal binds `save-clip` with the
//!   configured key as the preferred trigger.
//! - X11: `XGrabKey` on the root window.
//! - evdev (opt-in, `hotkey.evdev = true`): reads `/dev/input/event*`.
//!   The user must be in the `input` group. It starts only when the
//!   portal or X11 backend fails (or the session has none), so one key
//!   press never gives two clips.
//!
//! Each backend fails soft: it logs one line and points to `revry clip`
//! for a compositor bind.

use std::fmt;
use std::sync::{Arc, Mutex};

use revry_core::ipc::{HotkeyBackend, HotkeyInfo};

/// The bound key state. A backend writes it when it binds.
pub type SharedInfo = Arc<Mutex<HotkeyInfo>>;

fn set_info(info: &SharedInfo, backend: HotkeyBackend, trigger: Option<String>) {
    *info.lock().unwrap_or_else(|e| e.into_inner()) = HotkeyInfo {
        backend,
        trigger,
        hint: None,
    };
}

#[cfg(target_os = "linux")]
/// Mark the save key as not bound and tell the user how to bind it.
/// `backend` is the one that runs without a key (`None`: no backend).
fn set_unbound(info: &SharedInfo, backend: HotkeyBackend, hotkey: &Hotkey) {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let hint = bind_hint(&desktop, hotkey, portal_app_id());
    *info.lock().unwrap_or_else(|e| e.into_inner()) = HotkeyInfo {
        backend,
        trigger: None,
        hint: Some(hint),
    };
}

#[cfg(target_os = "linux")]
fn portal_app_id() -> &'static str {
    revry_capture::wayland::portal_app_id()
}

/// How the user binds the save key by hand on this desktop.
/// `desktop` is `XDG_CURRENT_DESKTOP`; `app_id` is the portal app id
/// (empty: the default).
pub fn bind_hint(desktop: &str, hotkey: &Hotkey, app_id: &str) -> String {
    let lower = desktop.to_ascii_lowercase();
    let is = |name: &str| lower.split(':').any(|d| d == name);
    if is("sway") {
        let m = &hotkey.mods;
        let mut keys: Vec<&str> = Vec::new();
        for (on, name) in [
            (m.ctrl, "Ctrl"),
            (m.alt, "Alt"),
            (m.shift, "Shift"),
            (m.logo, "Mod4"),
        ] {
            if on {
                keys.push(name);
            }
        }
        let key = match hotkey.key.as_str() {
            "Space" => "space".to_string(),
            k if k.len() == 1 => k.to_ascii_lowercase(),
            k => k.to_string(),
        };
        keys.push(&key);
        format!(
            "Add to the sway config: bindsym {} exec revry clip",
            keys.join("+")
        )
    } else if is("hyprland") {
        let m = &hotkey.mods;
        let mods: Vec<&str> = [
            (m.ctrl, "CTRL"),
            (m.alt, "ALT"),
            (m.shift, "SHIFT"),
            (m.logo, "SUPER"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        let id = if app_id.is_empty() {
            "dev.revry.Revry"
        } else {
            app_id
        };
        format!(
            "Add to hyprland.conf: bind = {}, {}, global, {id}:save-clip",
            mods.join(" "),
            hotkey.key
        )
    } else if is("gnome") {
        "Install gnome-control-center, or bind revry clip in Settings > Keyboard".into()
    } else {
        "Bind revry clip in your desktop's shortcut settings".into()
    }
}

/// The callback a backend calls on a key press.
pub type Trigger = Arc<dyn Fn() + Send + Sync>;

/// Called when a backend ends without a working hotkey.
type Fallback = Box<dyn FnOnce() + Send>;

const FALLBACK_HINT: &str = "bind `revry clip` in your compositor config instead";

/// Modifier keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

/// A parsed key combination, for example `Alt+F10`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkey {
    pub mods: Mods,
    /// Key name: `F1`..`F24`, `A`..`Z`, `0`..`9`, `Space`, `Print`,
    /// `Pause`, `Insert`, `Home`, `End`.
    pub key: String,
}

/// Hotkey parse error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bad hotkey: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

const NAMED: [&str; 6] = ["Space", "Print", "Pause", "Insert", "Home", "End"];

fn normalize_key(k: &str) -> Option<String> {
    let up = k.to_ascii_uppercase();
    if up.len() == 1 && up.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(up);
    }
    if let Some(n) = up.strip_prefix('F')
        && let Ok(n) = n.parse::<u8>()
        && (1..=24).contains(&n)
    {
        return Some(format!("F{n}"));
    }
    NAMED
        .iter()
        .find(|n| n.eq_ignore_ascii_case(k))
        .map(|n| n.to_string())
}

impl Hotkey {
    /// Parse `Mod+Mod+Key`. Case does not matter.
    pub fn parse(s: &str) -> Result<Self, ParseError> {
        let parts: Vec<&str> = s.split('+').map(str::trim).collect();
        let (key, mods_in) = parts
            .split_last()
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| ParseError(s.into()))?;
        let mut mods = Mods::default();
        for m in mods_in {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" => mods.alt = true,
                "shift" => mods.shift = true,
                "super" | "logo" | "meta" | "win" => mods.logo = true,
                _ => return Err(ParseError(format!("{s}: unknown modifier {m}"))),
            }
        }
        let key = normalize_key(key).ok_or_else(|| ParseError(format!("{s}: unknown key")))?;
        Ok(Self { mods, key })
    }

    /// The key as text, for example `Ctrl+Shift+S`.
    pub fn label(&self) -> String {
        let mut out = Vec::new();
        for (on, name) in [
            (self.mods.ctrl, "Ctrl"),
            (self.mods.alt, "Alt"),
            (self.mods.shift, "Shift"),
            (self.mods.logo, "Super"),
        ] {
            if on {
                out.push(name);
            }
        }
        out.push(&self.key);
        out.join("+")
    }

    /// The trigger in the XDG "shortcuts" format, for example `ALT+F10`.
    pub fn portal_trigger(&self) -> String {
        let mut out = Vec::new();
        for (on, name) in [
            (self.mods.ctrl, "CTRL"),
            (self.mods.alt, "ALT"),
            (self.mods.shift, "SHIFT"),
            (self.mods.logo, "LOGO"),
        ] {
            if on {
                out.push(name.to_string());
            }
        }
        let key = if self.key.len() == 1 {
            self.key.to_ascii_lowercase()
        } else {
            self.key.clone()
        };
        out.push(key);
        out.join("+")
    }

    /// The X11 keysym of the key.
    pub fn x11_keysym(&self) -> u32 {
        let k = self.key.as_str();
        if let Some(n) = k.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
            return 0xffbe + n - 1;
        }
        match k {
            "Space" => 0x20,
            "Print" => 0xff61,
            "Pause" => 0xff13,
            "Insert" => 0xff63,
            "Home" => 0xff50,
            "End" => 0xff57,
            // Letters use the lower case keysym; digits are ASCII.
            _ => u32::from(k.as_bytes()[0].to_ascii_lowercase()),
        }
    }

    /// The Linux input key code (`KEY_*`) of the key, if it has one.
    pub fn evdev_code(&self) -> Option<u16> {
        let k = self.key.as_str();
        if let Some(n) = k.strip_prefix('F').and_then(|n| n.parse::<u16>().ok()) {
            return match n {
                1..=10 => Some(58 + n),
                11 => Some(87),
                12 => Some(88),
                13..=24 => Some(183 + n - 13),
                _ => None,
            };
        }
        let rows: [(&str, u16); 3] = [("QWERTYUIOP", 16), ("ASDFGHJKL", 30), ("ZXCVBNM", 44)];
        if k.len() == 1 {
            let c = k.as_bytes()[0];
            if c.is_ascii_digit() {
                return Some(if c == b'0' {
                    11
                } else {
                    u16::from(c - b'1') + 2
                });
            }
            for (row, base) in rows {
                if let Some(i) = row.bytes().position(|b| b == c) {
                    return Some(base + i as u16);
                }
            }
            return None;
        }
        match k {
            "Space" => Some(57),
            "Print" => Some(99),
            "Pause" => Some(119),
            "Insert" => Some(110),
            "Home" => Some(102),
            "End" => Some(107),
            _ => None,
        }
    }
}

/// Start the hotkey backends for this session. Returns at once; each
/// backend runs on its own thread.
pub fn start(spec: &str, evdev: bool, trigger: Trigger, info: SharedInfo) {
    let hotkey = match Hotkey::parse(spec) {
        Ok(h) => h,
        Err(e) => {
            log::warn!("hotkey: {e}; {FALLBACK_HINT}");
            return;
        }
    };
    #[cfg(target_os = "linux")]
    {
        let env = |n: &str| std::env::var_os(n).is_some_and(|v| !v.is_empty());
        let fallback: Fallback = if evdev {
            let (h, t, i) = (hotkey.clone(), Arc::clone(&trigger), Arc::clone(&info));
            Box::new(move || evdev::spawn(h, t, i))
        } else {
            Box::new(|| {})
        };
        if env("WAYLAND_DISPLAY") {
            portal::spawn(hotkey, trigger, info, fallback);
        } else if env("DISPLAY") {
            x11::spawn(hotkey, trigger, info, fallback);
        } else {
            log::info!("hotkey: no Wayland or X11 session; {FALLBACK_HINT}");
            set_unbound(&info, HotkeyBackend::None, &hotkey);
            fallback();
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (hotkey, evdev, trigger, info);
        log::info!("hotkey: no backend on this platform; {FALLBACK_HINT}");
    }
}

#[cfg(target_os = "linux")]
mod portal {
    use ashpd::desktop::CreateSessionOptions;
    use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
    use futures_util::StreamExt;

    use super::{FALLBACK_HINT, Fallback, Hotkey, SharedInfo, Trigger, set_info, set_unbound};
    use revry_core::ipc::HotkeyBackend;

    pub fn spawn(hotkey: Hotkey, trigger: Trigger, info: SharedInfo, fallback: Fallback) {
        let r = std::thread::Builder::new()
            .name("revry-hotkey-portal".into())
            .spawn(move || {
                // ashpd shares one D-Bus connection with the capture code,
                // so use the same process-wide runtime.
                let rt = match revry_capture::wayland::portal_runtime() {
                    Ok(rt) => rt,
                    Err(e) => {
                        log::warn!("hotkey portal: runtime: {e}; {FALLBACK_HINT}");
                        set_unbound(&info, HotkeyBackend::None, &hotkey);
                        fallback();
                        return;
                    }
                };
                let result = rt.block_on(run(&hotkey, &trigger, &info));
                set_unbound(&info, HotkeyBackend::None, &hotkey);
                match result {
                    Err(e) => {
                        log::warn!("hotkey portal: GlobalShortcuts failed: {e}; {FALLBACK_HINT}");
                    }
                    Ok(()) => log::warn!("hotkey portal: the shortcut stream ended"),
                }
                fallback();
            });
        if let Err(e) = r {
            log::warn!("hotkey portal: thread: {e}");
        }
    }

    pub(super) fn portal_bound_trigger(desc: &str) -> Option<String> {
        let trimmed = desc.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    async fn run(hotkey: &Hotkey, trigger: &Trigger, info: &SharedInfo) -> ashpd::Result<()> {
        let portal = GlobalShortcuts::new().await?;
        let session = portal
            .create_session(CreateSessionOptions::default())
            .await?;
        let wanted = hotkey.portal_trigger();
        let shortcut =
            NewShortcut::new("save-clip", "Save a Revry clip").preferred_trigger(wanted.as_str());
        let bound = portal
            .bind_shortcuts(&session, &[shortcut], None, BindShortcutsOptions::default())
            .await?
            .response()?;
        for s in bound.shortcuts() {
            if s.id() == "save-clip" {
                if let Some(t) = portal_bound_trigger(s.trigger_description()) {
                    log::info!("hotkey portal: {} bound to {t}", s.id());
                    set_info(info, HotkeyBackend::Portal, Some(t));
                } else {
                    log::warn!("hotkey portal: {} has no trigger", s.id());
                    set_unbound(info, HotkeyBackend::Portal, hotkey);
                }
            } else {
                log::info!(
                    "hotkey portal: {} bound to {}",
                    s.id(),
                    s.trigger_description()
                );
            }
        }
        let mut activated = portal.receive_activated().await?;
        while let Some(a) = activated.next().await {
            if a.shortcut_id() == "save-clip" {
                trigger();
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{ConnectionExt, GrabMode, ModMask};

    use super::{FALLBACK_HINT, Fallback, Hotkey, SharedInfo, Trigger, set_info, set_unbound};
    use revry_core::ipc::HotkeyBackend;

    /// Turns the key events into one trigger for each physical press.
    #[derive(Default)]
    pub struct PressFilter {
        down: bool,
    }

    impl PressFilter {
        /// True for the first press after a release. With XKB detectable
        /// auto-repeat, a held key sends more presses and no release.
        pub fn press(&mut self) -> bool {
            !std::mem::replace(&mut self.down, true)
        }

        pub fn release(&mut self) {
            self.down = false;
        }
    }

    pub fn spawn(hotkey: Hotkey, trigger: Trigger, info: SharedInfo, fallback: Fallback) {
        let r = std::thread::Builder::new()
            .name("revry-hotkey-x11".into())
            .spawn(move || {
                if let Err(e) = run(&hotkey, &trigger, &info) {
                    log::warn!("hotkey x11: {e}; {FALLBACK_HINT}");
                }
                set_unbound(&info, HotkeyBackend::None, &hotkey);
                fallback();
            });
        if let Err(e) = r {
            log::warn!("hotkey x11: thread: {e}");
        }
    }

    fn run(
        hotkey: &Hotkey,
        trigger: &Trigger,
        info: &SharedInfo,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (conn, screen) = x11rb::connect(None)?;
        // Without this, the server sends a KeyRelease and a KeyPress for
        // each auto-repeat, and a held key would save many clips.
        let flags = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
        let detectable = conn.xkb_use_extension(1, 0)?.reply()?.supported
            && conn
                .xkb_per_client_flags(
                    xkb::ID::USE_CORE_KBD.into(),
                    flags,
                    flags,
                    xkb::BoolCtrl::from(0u8),
                    xkb::BoolCtrl::from(0u8),
                    xkb::BoolCtrl::from(0u8),
                )?
                .reply()
                .is_ok_and(|r| r.supported & flags != 0u32.into());
        if !detectable {
            return Err("the X server has no XKB detectable auto-repeat".into());
        }
        let root = conn.setup().roots[screen].root;
        let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
        let map = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per = usize::from(map.keysyms_per_keycode).max(1);
        let sym = hotkey.x11_keysym();
        let index = map
            .keysyms
            .chunks(per)
            .position(|syms| syms.contains(&sym))
            .ok_or("the key has no keycode in this keymap")?;
        let keycode = min + index as u8;
        let mut mods = ModMask::from(0u16);
        for (on, m) in [
            (hotkey.mods.ctrl, ModMask::CONTROL),
            (hotkey.mods.alt, ModMask::M1),
            (hotkey.mods.shift, ModMask::SHIFT),
            (hotkey.mods.logo, ModMask::M4),
        ] {
            if on {
                mods |= m;
            }
        }
        // Grab with and without Num Lock (M2) and Caps Lock.
        for extra in [
            ModMask::from(0u16),
            ModMask::M2,
            ModMask::LOCK,
            ModMask::M2 | ModMask::LOCK,
        ] {
            conn.grab_key(
                false,
                root,
                mods | extra,
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .check()?;
        }
        log::info!("hotkey x11: grabbed {}", hotkey.portal_trigger());
        set_info(info, HotkeyBackend::X11, Some(hotkey.label()));
        let mut filter = PressFilter::default();
        loop {
            match conn.wait_for_event()? {
                Event::KeyPress(_) if filter.press() => trigger(),
                Event::KeyRelease(_) => filter.release(),
                _ => {}
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod evdev {
    use std::io::Read;

    use super::{FALLBACK_HINT, Hotkey, Mods, SharedInfo, Trigger, set_info};
    use revry_core::ipc::HotkeyBackend;

    const EV_KEY: u16 = 1;
    /// `struct input_event`: timeval, then type, code, value.
    const EVENT_SIZE: usize = std::mem::size_of::<libc::timeval>() + 8;

    pub fn spawn(hotkey: Hotkey, trigger: Trigger, info: SharedInfo) {
        let Some(code) = hotkey.evdev_code() else {
            log::warn!("hotkey evdev: no key code for {}", hotkey.key);
            return;
        };
        let devices: Vec<_> = std::fs::read_dir("/dev/input")
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("event"))
            })
            .collect();
        let mut opened = 0;
        for path in devices {
            let Ok(file) = std::fs::File::open(&path) else {
                continue;
            };
            opened += 1;
            let (hotkey, trigger) = (hotkey.clone(), trigger.clone());
            let _ = std::thread::Builder::new()
                .name("revry-hotkey-evdev".into())
                .spawn(move || read_loop(file, code, hotkey.mods, &trigger));
        }
        if opened == 0 {
            log::warn!(
                "hotkey evdev: cannot open /dev/input/event* (join the `input` group); {FALLBACK_HINT}"
            );
        } else {
            log::info!("hotkey evdev: reading {opened} devices");
            set_info(&info, HotkeyBackend::Evdev, Some(hotkey.label()));
        }
    }

    fn read_loop(mut file: std::fs::File, code: u16, want: Mods, trigger: &Trigger) {
        let mut held = Mods::default();
        let mut buf = [0u8; EVENT_SIZE];
        while file.read_exact(&mut buf).is_ok() {
            let t = EVENT_SIZE - 8;
            let ty = u16::from_ne_bytes([buf[t], buf[t + 1]]);
            let c = u16::from_ne_bytes([buf[t + 2], buf[t + 3]]);
            let value = i32::from_ne_bytes([buf[t + 4], buf[t + 5], buf[t + 6], buf[t + 7]]);
            if ty != EV_KEY {
                continue;
            }
            let down = value != 0;
            match c {
                29 | 97 => held.ctrl = down,
                56 | 100 => held.alt = down,
                42 | 54 => held.shift = down,
                125 | 126 => held.logo = down,
                _ if c == code && value == 1 && held == want => trigger(),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default() {
        let h = Hotkey::parse("Alt+F10").unwrap();
        assert!(h.mods.alt && !h.mods.ctrl && !h.mods.shift && !h.mods.logo);
        assert_eq!(h.key, "F10");
        assert_eq!(h.portal_trigger(), "ALT+F10");
        assert_eq!(h.x11_keysym(), 0xffc7);
        assert_eq!(h.evdev_code(), Some(68));
    }

    #[test]
    fn parses_mixed_case_and_letters() {
        let h = Hotkey::parse("ctrl + SHIFT + s").unwrap();
        assert!(h.mods.ctrl && h.mods.shift);
        assert_eq!(h.key, "S");
        assert_eq!(h.portal_trigger(), "CTRL+SHIFT+s");
        assert_eq!(h.x11_keysym(), u32::from(b's'));
        assert_eq!(h.evdev_code(), Some(31));
        let h = Hotkey::parse("Super+Print").unwrap();
        assert!(h.mods.logo);
        assert_eq!(h.portal_trigger(), "LOGO+Print");
        assert_eq!(h.evdev_code(), Some(99));
    }

    #[test]
    fn key_codes() {
        let code = |s: &str| Hotkey::parse(s).unwrap().evdev_code();
        assert_eq!(code("F1"), Some(59));
        assert_eq!(code("F11"), Some(87));
        assert_eq!(code("F12"), Some(88));
        assert_eq!(code("F13"), Some(183));
        assert_eq!(code("1"), Some(2));
        assert_eq!(code("0"), Some(11));
        assert_eq!(code("Q"), Some(16));
        assert_eq!(code("M"), Some(50));
        assert_eq!(Hotkey::parse("F1").unwrap().x11_keysym(), 0xffbe);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn held_key_triggers_once() {
        let mut f = x11::PressFilter::default();
        assert!(f.press());
        assert!(!f.press());
        assert!(!f.press());
        f.release();
        assert!(f.press());
    }

    #[test]
    fn label_is_the_key_text() {
        assert_eq!(Hotkey::parse("alt+f10").unwrap().label(), "Alt+F10");
        assert_eq!(
            Hotkey::parse("shift+ctrl+s").unwrap().label(),
            "Ctrl+Shift+S"
        );
    }

    #[test]
    fn rejects_bad() {
        assert!(Hotkey::parse("").is_err());
        assert!(Hotkey::parse("Alt+").is_err());
        assert!(Hotkey::parse("Hyper+F1").is_err());
        assert!(Hotkey::parse("Alt+F25").is_err());
        assert!(Hotkey::parse("Alt+Banana").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_portal_trigger_is_treated_as_unbound() {
        assert_eq!(portal::portal_bound_trigger(""), None);
        assert_eq!(portal::portal_bound_trigger("   "), None);
        assert_eq!(
            portal::portal_bound_trigger("Alt+F10").as_deref(),
            Some("Alt+F10")
        );
    }

    #[test]
    fn hint_for_each_desktop() {
        let k = Hotkey::parse("Ctrl+Alt+S").unwrap();
        assert_eq!(
            bind_hint("sway", &k, ""),
            "Add to the sway config: bindsym Ctrl+Alt+s exec revry clip"
        );
        let super_f = Hotkey::parse("Super+F10").unwrap();
        assert_eq!(
            bind_hint("sway", &super_f, ""),
            "Add to the sway config: bindsym Mod4+F10 exec revry clip"
        );
        assert_eq!(
            bind_hint("Hyprland", &Hotkey::parse("Alt+F10").unwrap(), ""),
            "Add to hyprland.conf: bind = ALT, F10, global, dev.revry.Revry:save-clip"
        );
        assert_eq!(
            bind_hint("Hyprland", &Hotkey::parse("Ctrl+Shift+F9").unwrap(), "x.Y"),
            "Add to hyprland.conf: bind = CTRL SHIFT, F9, global, x.Y:save-clip"
        );
        let want = "Install gnome-control-center, or bind revry clip in Settings > Keyboard";
        assert_eq!(bind_hint("GNOME", &k, ""), want);
        assert_eq!(bind_hint("ubuntu:GNOME", &k, ""), want);
        let other = "Bind revry clip in your desktop's shortcut settings";
        assert_eq!(bind_hint("KDE", &k, ""), other);
        assert_eq!(bind_hint("", &k, ""), other);
    }
}
