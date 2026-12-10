//! System tray (StatusNotifierItem through `ksni` on Linux).
//!
//! The tray runs on its own thread: the menu items are not `Send`.
//! Without a D-Bus session or a tray host it logs one line and stops.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use revry_core::ipc::StatusInfo;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use crate::Daemon;

const ICON_IDLE: &[u8] = include_bytes!("../../../assets/icons/tray/revry-tray-32.png");
const ICON_REC: &[u8] = include_bytes!("../../../assets/icons/tray/revry-tray-rec-32.png");

/// The status line of the menu.
pub fn status_line(s: &StatusInfo) -> String {
    let state = if s.paused {
        "Paused"
    } else if s.halted {
        "Stopped (no screen share)"
    } else if s.buffering {
        "Buffering"
    } else {
        "Waiting"
    };
    let mut out = format!("{state}: {} s in buffer", s.buffer_seconds);
    if s.drops > 0 {
        out.push_str(&format!(", {} dropped", s.drops));
    }
    out
}

fn decode_icon(png_bytes: &[u8]) -> Option<Icon> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        _ => return None,
    };
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

/// Start the tray thread.
pub fn spawn(daemon: &Arc<Daemon>) {
    let d = Arc::clone(daemon);
    let r = std::thread::Builder::new()
        .name("revry-tray".into())
        .spawn(move || run(&d));
    if let Err(e) = r {
        log::warn!("tray: thread: {e}");
    }
}

fn spawn_ui() {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("revry-ui")))
        .filter(|p| p.exists());
    let program = sibling.unwrap_or_else(|| "revry-ui".into());
    spawn_reaped(Command::new(&program), &program.display().to_string());
}

/// Start `cmd` and wait for it on a detached thread, so the ended child
/// does not stay as a zombie.
fn spawn_reaped(mut cmd: Command, what: &str) {
    match cmd.spawn() {
        Ok(mut child) => {
            let r = std::thread::Builder::new()
                .name("revry-reap".into())
                .spawn(move || drop(child.wait()));
            if let Err(e) = r {
                log::warn!("tray: cannot wait for {what}: {e}");
            }
        }
        Err(e) => log::warn!("tray: cannot start {what}: {e}"),
    }
}

fn open_folder(dir: &Path) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        log::warn!("tray: cannot create {}: {e}", dir.display());
        return;
    }
    let mut cmd = Command::new("xdg-open");
    cmd.arg(dir);
    spawn_reaped(cmd, "xdg-open");
}

fn run(daemon: &Arc<Daemon>) {
    let status = MenuItem::new("Starting", false, None);
    let save = MenuItem::new("Save clip", true, None);
    let pause = MenuItem::new("Pause", true, None);
    let ui = MenuItem::new("Open Revry", true, None);
    let folder = MenuItem::new("Open clips folder", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    let sep = PredefinedMenuItem::separator();
    let sep2 = PredefinedMenuItem::separator();
    if let Err(e) = menu.append_items(&[&status, &sep, &save, &pause, &sep2, &ui, &folder, &quit]) {
        log::warn!("tray: menu: {e}");
        return;
    }
    let (idle, rec) = (decode_icon(ICON_IDLE), decode_icon(ICON_REC));
    let mut builder = TrayIconBuilder::new()
        .with_id("revry")
        .with_title("Revry")
        .with_tooltip("Revry replay buffer")
        .with_menu(Box::new(menu));
    if let Some(i) = idle.clone() {
        builder = builder.with_icon(i);
    }
    let tray = match builder.build() {
        Ok(t) => t,
        Err(e) => {
            log::warn!("tray: not available ({e}); use `revry status` and `revry clip`");
            return;
        }
    };
    log::info!("tray: ready");
    let events = MenuEvent::receiver();
    let mut last: Option<StatusInfo> = None;
    let mut next_update = Instant::now();
    while !daemon.stop_flag().load(Ordering::Relaxed) {
        if let Ok(ev) = events.recv_timeout(Duration::from_millis(250)) {
            let id = ev.id();
            if id == save.id() {
                let d = Arc::clone(daemon);
                std::thread::spawn(move || {
                    if let Err(e) = d.clip() {
                        log::warn!("tray clip: {e}");
                    }
                });
            } else if id == pause.id() {
                let d = Arc::clone(daemon);
                let s = d.status();
                let resume = s.paused || s.halted;
                std::thread::spawn(move || d.set_paused(!resume));
                next_update = Instant::now();
            } else if id == ui.id() {
                spawn_ui();
            } else if id == folder.id() {
                open_folder(daemon.save_dir());
            } else if id == quit.id() {
                daemon.request_stop();
            }
        }
        if Instant::now() >= next_update {
            next_update = Instant::now() + Duration::from_secs(1);
            let s = daemon.status();
            if last.as_ref() != Some(&s) {
                status.set_text(status_line(&s));
                pause.set_text(if s.paused || s.halted {
                    "Resume"
                } else {
                    "Pause"
                });
                if last.as_ref().is_none_or(|l| l.buffering != s.buffering) {
                    let icon = if s.buffering { &rec } else { &idle };
                    let _ = tray.set_icon(icon.clone());
                }
                last = Some(s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text() {
        let mut s = StatusInfo {
            buffering: true,
            paused: false,
            halted: false,
            buffer_seconds: 42,
            retained_seconds: 0,
            drops: 0,
            hotkey_hint: None,
        };
        assert_eq!(status_line(&s), "Buffering: 42 s in buffer");
        s.drops = 3;
        assert_eq!(status_line(&s), "Buffering: 42 s in buffer, 3 dropped");
        s.paused = true;
        s.buffering = false;
        s.drops = 0;
        assert!(status_line(&s).starts_with("Paused"));
        s.paused = false;
        s.halted = true;
        assert!(status_line(&s).starts_with("Stopped"));
    }

    #[test]
    fn icons_decode() {
        assert!(decode_icon(ICON_IDLE).is_some());
        assert!(decode_icon(ICON_REC).is_some());
    }
}
