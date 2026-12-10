//! Focused application detection for per-app audio routing.
//!
//! On X11, reads `_NET_ACTIVE_WINDOW` and maps it to a process name (via
//! `_NET_WM_PID` or `WM_CLASS`). Wayland exposes no portable active-window
//! protocol, so Wayland sessions fall back to the running allowlist app
//! from `capture.apps`.

use std::path::Path;

use crate::allowlist;

/// Normalize an app or binary name for audio routing rules.
pub fn normalize_app_name(name: &str) -> String {
    let base = name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    base.strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(base)
}

/// First NUL-separated string of an X11 `WM_CLASS` property (instance name).
pub fn parse_wm_class(bytes: &[u8]) -> Option<String> {
    let first = bytes.split(|&b| b == 0).next()?;
    let name = normalize_app_name(&String::from_utf8_lossy(first));
    (!name.is_empty()).then_some(name)
}

/// Process name for `pid` under `proc_root` (normally `/proc`).
///
/// Uses the `cmdline` executable basename when it ends with `.exe` (Wine
/// and Proton games), otherwise `comm`.
pub fn proc_app_name(proc_root: &Path, pid: u32) -> Option<String> {
    let dir = proc_root.join(pid.to_string());
    if let Ok(cmd) = std::fs::read(dir.join("cmdline"))
        && let Some(arg0) = cmd.split(|&b| b == 0).next().filter(|a| !a.is_empty())
    {
        let arg0 = String::from_utf8_lossy(arg0);
        let base = arg0.rsplit(['/', '\\']).next().unwrap_or(&arg0);
        if base.to_ascii_lowercase().ends_with(".exe") {
            let norm = normalize_app_name(base);
            if !norm.is_empty() {
                return Some(norm);
            }
        }
    }
    let comm = std::fs::read_to_string(dir.join("comm")).ok()?;
    let norm = normalize_app_name(&comm);
    (!norm.is_empty()).then_some(norm)
}

/// First allowlist entry matching any running process name.
pub fn running_allowlist_app<'a>(
    apps: &[String],
    names: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    if apps.is_empty() {
        return None;
    }
    let names: Vec<&str> = names.into_iter().collect();
    apps.iter().find_map(|app| {
        names
            .iter()
            .any(|n| allowlist::name_matches(app, n))
            .then(|| normalize_app_name(app))
            .filter(|s| !s.is_empty())
    })
}

/// Polls the focused app and emits changes for `AudioCapture::set_focus`.
pub struct FocusTracker {
    allowlist_apps: Vec<String>,
    use_x11: bool,
    x11: Option<X11Focus>,
    last: Option<String>,
}

impl FocusTracker {
    pub fn new(allowlist_apps: Vec<String>) -> Self {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        Self {
            allowlist_apps,
            use_x11: !wayland && display,
            x11: None,
            last: None,
        }
    }

    /// Current known focused app.
    pub fn current(&self) -> Option<String> {
        self.last.clone()
    }

    /// Poll the current focus. Returns `Some(next)` only when it changed.
    pub fn poll(&mut self) -> Option<Option<String>> {
        let next = self.detect();
        if next != self.last {
            self.last = next.clone();
            Some(next)
        } else {
            None
        }
    }

    fn detect(&mut self) -> Option<String> {
        if self.use_x11 {
            if self.x11.is_none() {
                self.x11 = X11Focus::connect();
            }
            if let Some(x11) = &self.x11 {
                match x11.active_app() {
                    Ok(app) => {
                        if app.is_some() {
                            return app;
                        }
                    }
                    Err(()) => {
                        self.x11 = None;
                    }
                }
            }
        }
        if self.allowlist_apps.is_empty() {
            return None;
        }
        let names = allowlist::process_names(Path::new("/proc"));
        running_allowlist_app(&self.allowlist_apps, names.iter().map(String::as_str))
    }
}

struct X11Focus {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    net_active_window: u32,
    net_wm_pid: u32,
}

impl X11Focus {
    fn connect() -> Option<Self> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;

        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let net_active_window = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let net_wm_pid = conn
            .intern_atom(false, b"_NET_WM_PID")
            .ok()?
            .reply()
            .ok()?
            .atom;
        Some(Self {
            conn,
            root,
            net_active_window,
            net_wm_pid,
        })
    }

    fn active_app(&self) -> Result<Option<String>, ()> {
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

        let reply = self
            .conn
            .get_property(
                false,
                self.root,
                self.net_active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .map_err(|_| ())?
            .reply()
            .map_err(|_| ())?;
        let Some(win) = reply
            .value32()
            .and_then(|mut it| it.next())
            .filter(|&w| w != 0)
        else {
            return Ok(None);
        };
        if let Ok(cookie) =
            self.conn
                .get_property(false, win, self.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            && let Ok(pid_reply) = cookie.reply()
            && let Some(pid) = pid_reply.value32().and_then(|mut it| it.next())
            && let Some(name) = proc_app_name(Path::new("/proc"), pid)
        {
            return Ok(Some(name));
        }
        if let Ok(cookie) =
            self.conn
                .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
            && let Ok(class_reply) = cookie.reply()
            && let Some(name) = parse_wm_class(&class_reply.value)
        {
            return Ok(Some(name));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths_and_exe() {
        assert_eq!(normalize_app_name("CS2"), "cs2");
        assert_eq!(normalize_app_name("/usr/bin/cs2"), "cs2");
        assert_eq!(
            normalize_app_name(r"C:\Games\EldenRing\EldenRing.EXE"),
            "eldenring"
        );
        assert_eq!(normalize_app_name("  "), "");
    }

    #[test]
    fn parses_wm_class_instance() {
        assert_eq!(
            parse_wm_class(b"cs2\0Counter-Strike 2\0"),
            Some("cs2".into())
        );
        assert_eq!(parse_wm_class(b"\0Class\0"), None);
        assert_eq!(parse_wm_class(b""), None);
    }

    #[test]
    fn reads_proc_app_name_for_native_and_wine() {
        let tmp = tempfile::tempdir().unwrap();
        let native = tmp.path().join("100");
        std::fs::create_dir(&native).unwrap();
        std::fs::write(native.join("comm"), "cs2\n").unwrap();
        std::fs::write(native.join("cmdline"), b"/opt/cs2/cs2\0-vulkan\0").unwrap();
        assert_eq!(proc_app_name(tmp.path(), 100), Some("cs2".into()));

        let wine = tmp.path().join("200");
        std::fs::create_dir(&wine).unwrap();
        std::fs::write(wine.join("comm"), "wine64-preload\n").unwrap();
        std::fs::write(
            wine.join("cmdline"),
            b"C:\\Games\\EldenRing\\eldenring.exe\0",
        )
        .unwrap();
        assert_eq!(proc_app_name(tmp.path(), 200), Some("eldenring".into()));
    }

    #[test]
    fn picks_running_allowlist_app() {
        let apps = vec!["dota2".into(), "EldenRing.exe".into()];
        assert_eq!(
            running_allowlist_app(&apps, ["bash", "eldenring.exe"]),
            Some("eldenring".into())
        );
        assert_eq!(running_allowlist_app(&apps, ["bash", "steam"]), None);
        assert_eq!(running_allowlist_app(&[], ["cs2"]), None);
    }
}
