use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use revry_core::config::{self, Config};
use revry_core::gpu::{self, PciGpu};
use revry_core::ipc::{self, DaemonInfo, Request, Response, StatusInfo};
use revry_core::profile::{GpuProfile, ProfileSet, Vendor};

const IPC_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
struct GpuEntry {
    card: String,
    gpu: PciGpu,
    driver: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FfmpegInfo {
    version: String,
    nvenc: Vec<&'static str>,
    vaapi: Vec<&'static str>,
    software: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PortalInfo {
    screencast: bool,
    global_shortcuts: bool,
    note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub revry_version: String,
    pub distro: String,
    pub kernel: String,
    pub desktop: String,
    pub session: String,
    pub gpus: Vec<String>,
    pub profile: String,
    pub encoder_backend: String,
    pub ffmpeg_version: String,
    pub ffmpeg_nvenc: String,
    pub ffmpeg_vaapi: String,
    pub ffmpeg_software: String,
    pub pipewire_version: String,
    pub portal_screencast: String,
    pub portal_global_shortcuts: String,
    pub daemon_status: String,
}

impl DoctorReport {
    pub fn format_paste_ready(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "```text");
        let _ = writeln!(out, "Revry: {}", self.revry_version);
        let _ = writeln!(out, "Distro: {}", self.distro);
        let _ = writeln!(out, "Kernel: {}", self.kernel);
        let _ = writeln!(
            out,
            "Desktop / Session: {} / {}",
            self.desktop, self.session
        );
        if self.gpus.is_empty() {
            let _ = writeln!(out, "GPU: none");
        } else {
            for gpu in &self.gpus {
                let _ = writeln!(out, "GPU: {gpu}");
            }
        }
        let _ = writeln!(out, "Profile: {}", self.profile);
        let _ = writeln!(out, "Encoder backend: {}", self.encoder_backend);
        let _ = writeln!(out, "FFmpeg: {}", self.ffmpeg_version);
        let _ = writeln!(
            out,
            "FFmpeg encoders: nvenc=[{}], vaapi=[{}], software=[{}]",
            self.ffmpeg_nvenc, self.ffmpeg_vaapi, self.ffmpeg_software
        );
        let _ = writeln!(out, "PipeWire: {}", self.pipewire_version);
        let _ = writeln!(
            out,
            "Portals: ScreenCast={}, GlobalShortcuts={}",
            self.portal_screencast, self.portal_global_shortcuts
        );
        let _ = writeln!(out, "Daemon: {}", self.daemon_status);
        let _ = writeln!(out, "```");
        out
    }
}

pub fn run() -> Result<(), String> {
    let report = collect();
    print!("{}", report.format_paste_ready());
    Ok(())
}

fn collect() -> DoctorReport {
    let distro = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| parse_os_release(&s))
        .unwrap_or_else(|| "unknown".into());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| run_cmd("uname", &["-r"]))
        .unwrap_or_else(|| "unknown".into());
    let desktop = env_nonempty("XDG_CURRENT_DESKTOP").unwrap_or_else(|| "unknown".into());
    let session = env_nonempty("XDG_SESSION_TYPE").unwrap_or_else(|| "unknown".into());

    let gpu_entries = probe_drm_with_drivers(Path::new("/sys/class/drm"));
    let gpus = gpu_entries
        .iter()
        .map(|entry| {
            let driver = entry.driver.as_deref().unwrap_or("unknown");
            format!("{}: {} ({driver})", entry.card, entry.gpu.pci_id())
        })
        .collect();

    let daemon_status_res = query_status();
    let daemon_info_res = if daemon_status_res.is_ok() {
        query_info()
    } else {
        None
    };

    let (profile, encoder_backend) = summarize_profile(&gpu_entries, daemon_info_res.as_ref());

    let ffmpeg = probe_ffmpeg();
    let pipewire_version = run_cmd("pipewire", &["--version"])
        .and_then(|out| parse_pipewire_version(&out))
        .unwrap_or_else(|| "not found".into());
    let portals = probe_portals();
    let (portal_screencast, portal_global_shortcuts) = match portals.note {
        Some(ref note) => (note.clone(), note.clone()),
        None => (
            yes_no(portals.screencast).into(),
            global_shortcuts_line(portals.global_shortcuts, &desktop),
        ),
    };

    let daemon_status = match daemon_status_res {
        Ok(s) => format!(
            "running (buffering={}, paused={}, halted={}, buffer={}s, retained={}s, drops={})",
            s.buffering, s.paused, s.halted, s.buffer_seconds, s.retained_seconds, s.drops
        ),
        Err(_) => "not running".into(),
    };

    DoctorReport {
        revry_version: env!("CARGO_PKG_VERSION").into(),
        distro,
        kernel,
        desktop,
        session,
        gpus,
        profile,
        encoder_backend,
        ffmpeg_version: ffmpeg.version,
        ffmpeg_nvenc: join_or_none(&ffmpeg.nvenc),
        ffmpeg_vaapi: join_or_none(&ffmpeg.vaapi),
        ffmpeg_software: join_or_none(&ffmpeg.software),
        pipewire_version,
        portal_screencast,
        portal_global_shortcuts,
        daemon_status,
    }
}

fn global_shortcuts_line(exported: bool, desktop: &str) -> String {
    let backend = exported
        .then(|| backend_supports_global_shortcuts(desktop))
        .flatten();
    let provider =
        (exported && backend != Some(false) && desktop.to_ascii_lowercase().contains("gnome"))
            .then(gnome_provider_present)
            .flatten();
    let line = format_global_shortcuts(exported, backend, provider, desktop);
    if line != "available"
        || !desktop
            .to_ascii_lowercase()
            .split(':')
            .any(|d| d == "gnome")
    {
        return line;
    }
    let key = Config::load(&config::config_path())
        .unwrap_or_default()
        .hotkey
        .save_clip;
    let taken = GNOME_KEY_SCHEMAS
        .iter()
        .filter_map(|schema| run_cmd("gsettings", &["list-recursively", schema]))
        .find_map(|out| find_gnome_conflict(&out, &key));
    match taken {
        Some(by) => format!("available, but {key} is taken by GNOME ({by})"),
        None => line,
    }
}

/// The GNOME schemas whose keys can take a global key before the portal.
const GNOME_KEY_SCHEMAS: [&str; 5] = [
    "org.gnome.desktop.wm.keybindings",
    "org.gnome.shell.keybindings",
    "org.gnome.mutter.keybindings",
    "org.gnome.mutter.wayland.keybindings",
    "org.gnome.settings-daemon.plugins.media-keys",
];

/// A key as a sorted modifier list and a lower-case key name.
/// Takes the config form (`Ctrl+Shift+S`) or the GTK form (`<Control><Shift>s`).
fn normalize_accel(text: &str) -> Option<(Vec<&'static str>, String)> {
    let mut mods = Vec::new();
    let mut add = |name: &str| -> Option<()> {
        let m = match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "primary" => "ctrl",
            "alt" | "mod1" => "alt",
            "shift" => "shift",
            "super" | "mod4" | "logo" | "meta" | "win" => "super",
            _ => return None,
        };
        if !mods.contains(&m) {
            mods.push(m);
        }
        Some(())
    };
    let mut rest = text.trim();
    let key = if rest.starts_with('<') {
        while let Some(r) = rest.strip_prefix('<') {
            let (name, after) = r.split_once('>')?;
            add(name)?;
            rest = after;
        }
        rest
    } else {
        let mut parts: Vec<&str> = rest.split('+').map(str::trim).collect();
        let key = parts.pop()?;
        for p in parts {
            add(p)?;
        }
        key
    };
    if key.is_empty() {
        return None;
    }
    mods.sort_unstable();
    Some((mods, key.to_ascii_lowercase()))
}

/// The `schema key` in `gsettings list-recursively` text that binds
/// `save_key`, if any.
fn find_gnome_conflict(gsettings: &str, save_key: &str) -> Option<String> {
    let want = normalize_accel(save_key)?;
    gsettings.lines().find_map(|line| {
        let mut it = line.splitn(3, ' ');
        let (schema, key, value) = (it.next()?, it.next()?, it.next()?);
        let hit = value
            .split(['\'', '"'])
            .any(|v| normalize_accel(v).is_some_and(|a| a == want));
        hit.then(|| format!("{schema} {key}"))
    })
}

fn summarize_profile(gpu_entries: &[GpuEntry], info: Option<&DaemonInfo>) -> (String, String) {
    if let Some(info) = info {
        if let Some(prof) = info.active.as_ref().or(info.recommended.as_ref()) {
            return (
                format_profile(prof, None),
                vendor_backend(prof.architecture.vendor).into(),
            );
        }
        if info.profile_error.is_some() {
            return ("error (see daemon logs)".into(), "none".into());
        }
    }

    let pci_gpus: Vec<PciGpu> = gpu_entries.iter().map(|e| e.gpu).collect();
    let config = Config::load(&config::config_path()).unwrap_or_default();
    let set = ProfileSet::builtin();
    if let Some(prof) = gpu::resolve_profile(&set, &pci_gpus, config.profile.as_deref(), None) {
        let mut resolved = prof.clone();
        config.encode.apply(&mut resolved.recommended);
        let note = (info.is_none()).then_some("offline");
        return (
            format_profile(&resolved, note),
            vendor_backend(resolved.architecture.vendor).into(),
        );
    }

    ("none".into(), "none".into())
}

fn format_profile(profile: &GpuProfile, note: Option<&str>) -> String {
    let base = format!(
        "{}/{} ({}, {})",
        vendor_name(profile.architecture.vendor),
        profile.architecture.generation,
        profile.recommended.codec,
        profile.recommended.rate_control
    );
    match note {
        Some(n) => format!("{base} [{n}]"),
        None => base,
    }
}

fn vendor_name(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Nvidia => "nvidia",
        Vendor::Amd => "amd",
        Vendor::Intel => "intel",
    }
}

fn vendor_backend(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Nvidia => "nvenc",
        Vendor::Amd | Vendor::Intel => "vaapi",
    }
}

fn query_status() -> Result<StatusInfo, ()> {
    let sock = ipc::socket_path();
    match crate::send_to(&sock, &Request::Status, Some(IPC_TIMEOUT)) {
        Ok(Response::Status(status)) => Ok(status),
        _ => Err(()),
    }
}

fn query_info() -> Option<DaemonInfo> {
    let sock = ipc::socket_path();
    match crate::send_to(&sock, &Request::Info, Some(IPC_TIMEOUT)) {
        Ok(Response::Info(info)) => Some(info),
        _ => None,
    }
}

fn probe_drm_with_drivers(drm_root: &Path) -> Vec<GpuEntry> {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return Vec::new();
    };
    let mut cards: Vec<(String, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let n = name.strip_prefix("card")?;
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some((name, e.path()))
        })
        .collect();
    cards.sort();

    let mut out = Vec::new();
    for (card, path) in cards {
        let dev = path.join("device");
        let Some(vendor_id) = read_hex(&dev.join("vendor")) else {
            continue;
        };
        let Some(device_id) = read_hex(&dev.join("device")) else {
            continue;
        };
        let vram_bytes = std::fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|t| t.trim().parse().ok());
        let driver = std::fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        out.push(GpuEntry {
            card,
            gpu: PciGpu {
                vendor_id,
                device_id,
                vram_bytes,
            },
            driver,
        });
    }
    out
}

fn read_hex(path: &Path) -> Option<u16> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    u16::from_str_radix(trimmed.strip_prefix("0x").unwrap_or(trimmed), 16).ok()
}

fn probe_ffmpeg() -> FfmpegInfo {
    let version = run_cmd("ffmpeg", &["-hide_banner", "-version"])
        .and_then(|out| parse_ffmpeg_version(&out))
        .unwrap_or_else(|| "not found".into());
    let encoders_out = run_cmd("ffmpeg", &["-hide_banner", "-encoders"]).unwrap_or_default();
    let (nvenc, vaapi, software) = parse_ffmpeg_encoders(&encoders_out);
    FfmpegInfo {
        version,
        nvenc,
        vaapi,
        software,
    }
}

fn probe_portals() -> PortalInfo {
    if let Some(out) = run_cmd(
        "busctl",
        &[
            "--user",
            "introspect",
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
        ],
    ) {
        return parse_portal_interfaces(&out);
    }
    if let Some(out) = run_cmd(
        "gdbus",
        &[
            "introspect",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
        ],
    ) {
        return parse_portal_interfaces(&out);
    }
    PortalInfo {
        screencast: false,
        global_shortcuts: false,
        note: Some("unknown".into()),
    }
}

const IMPL_GLOBAL_SHORTCUTS: &str = "org.freedesktop.impl.portal.GlobalShortcuts";
const GNOME_SHORTCUTS_PROVIDER: &str = "org.gnome.Settings.GlobalShortcutsProvider";

/// Whether a backend in the preferred list of this session implements
/// `GlobalShortcuts`. `None`: no portals config, so no answer.
fn backend_supports_global_shortcuts(desktop: &str) -> Option<bool> {
    let env = |k: &str| env_nonempty(k);
    backend_supports_interface_in(
        desktop,
        IMPL_GLOBAL_SHORTCUTS,
        &portal_conf_dirs(&env),
        &portal_backend_dirs(&env),
    )
}

fn home_dir(env: &dyn Fn(&str) -> Option<String>, rel: &str, var: &str) -> Option<PathBuf> {
    env(var)
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(rel)))
}

fn split_dirs(value: Option<String>, default: &str) -> Vec<PathBuf> {
    value
        .unwrap_or_else(|| default.into())
        .split(':')
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// The dirs where xdg-desktop-portal looks for `portals.conf`, in order.
fn portal_conf_dirs(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    dirs.extend(home_dir(env, ".config", "XDG_CONFIG_HOME"));
    dirs.extend(split_dirs(env("XDG_CONFIG_DIRS"), "/etc/xdg"));
    dirs.push(PathBuf::from("/etc"));
    dirs.extend(home_dir(env, ".local/share", "XDG_DATA_HOME"));
    dirs.extend(split_dirs(
        env("XDG_DATA_DIRS"),
        "/usr/local/share:/usr/share",
    ));
    dirs.into_iter()
        .map(|d| d.join("xdg-desktop-portal"))
        .collect()
}

/// The dirs with the backend `.portal` files.
fn portal_backend_dirs(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    split_dirs(env("XDG_DATA_DIRS"), "/usr/local/share:/usr/share")
        .into_iter()
        .map(|d| d.join("xdg-desktop-portal/portals"))
        .collect()
}

fn backend_supports_interface_in(
    desktop: &str,
    interface: &str,
    conf_dirs: &[PathBuf],
    portal_dirs: &[PathBuf],
) -> Option<bool> {
    let mut names: Vec<String> = desktop
        .split(':')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "unknown")
        .map(|d| format!("{d}-portals.conf"))
        .collect();
    names.push("portals.conf".into());

    let conf_text = names.iter().find_map(|name| {
        conf_dirs
            .iter()
            .find_map(|dir| std::fs::read_to_string(dir.join(name)).ok())
    })?;
    let has_interface = |file: &Path| {
        std::fs::read_to_string(file).is_ok_and(|t| portal_file_has_interface(&t, interface))
    };
    let backends = parse_preferred_backends(&conf_text, interface)?;
    Some(backends.iter().any(|backend| {
        if backend == "*" {
            portal_dirs
                .iter()
                .filter_map(|d| std::fs::read_dir(d).ok())
                .flatten()
                .flatten()
                .any(|e| has_interface(&e.path()))
        } else {
            portal_dirs
                .iter()
                .any(|d| has_interface(&d.join(format!("{backend}.portal"))))
        }
    }))
}

fn parse_preferred_backends(conf: &str, interface: &str) -> Option<Vec<String>> {
    let mut in_preferred = false;
    let mut exact = None;
    let mut default = None;
    for raw in conf.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_preferred = line == "[preferred]";
            continue;
        }
        if !in_preferred {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k == interface {
            exact = Some(v.to_string());
        } else if k == "default" {
            default = Some(v.to_string());
        }
    }
    let list = exact.or(default)?;
    Some(
        list.split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "none")
            .map(str::to_string)
            .collect(),
    )
}

fn portal_file_has_interface(text: &str, interface: &str) -> bool {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("Interfaces="))
        .is_some_and(|rest| rest.split(';').any(|i| i.trim() == interface))
}

/// Whether the GNOME shortcuts provider (from gnome-control-center) is on
/// the session bus, owned or activatable. `None`: no tool to ask.
fn gnome_provider_present() -> Option<bool> {
    let busctl = run_cmd("busctl", &["--user", "--no-pager", "list"]);
    if let Some(out) = busctl {
        return Some(bus_names_contain(&out, GNOME_SHORTCUTS_PROVIDER));
    }
    let call = |method: &str| {
        run_cmd(
            "gdbus",
            &[
                "call",
                "--session",
                "--dest",
                "org.freedesktop.DBus",
                "--object-path",
                "/org/freedesktop/DBus",
                "--method",
                method,
            ],
        )
    };
    let owned = call("org.freedesktop.DBus.ListNames")?;
    let activatable = call("org.freedesktop.DBus.ListActivatableNames").unwrap_or_default();
    Some(
        bus_names_contain(&owned, GNOME_SHORTCUTS_PROVIDER)
            || bus_names_contain(&activatable, GNOME_SHORTCUTS_PROVIDER),
    )
}

/// True when `name` is one word of the `busctl list` or `gdbus` output.
fn bus_names_contain(text: &str, name: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'))
        .any(|w| w == name)
}

/// The `GlobalShortcuts` line of the report.
/// - `exported`: the portal exports the interface.
/// - `backend`: a backend of the session implements it (`None`: unknown).
/// - `gnome_provider`: the GNOME provider is on the bus (`None`: unknown).
fn format_global_shortcuts(
    exported: bool,
    backend: Option<bool>,
    gnome_provider: Option<bool>,
    desktop: &str,
) -> String {
    let has = |name: &str| desktop.to_ascii_lowercase().split(':').any(|d| d == name);
    if !exported || backend == Some(false) {
        if desktop == "unknown" || desktop.is_empty() {
            "unavailable".into()
        } else {
            format!("not supported by {desktop}")
        }
    } else if has("gnome") && gnome_provider == Some(false) {
        "needs gnome-control-center".into()
    } else if has("hyprland") {
        "available (needs a global bind in hyprland.conf)".into()
    } else {
        "available".into()
    }
}

fn parse_os_release(text: &str) -> Option<String> {
    let mut pretty = None;
    let mut name = None;
    let mut version = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
            pretty = Some(unquote(v));
        } else if let Some(v) = line.strip_prefix("NAME=") {
            name = Some(unquote(v));
        } else if let Some(v) = line.strip_prefix("VERSION_ID=") {
            version = Some(unquote(v));
        }
    }
    pretty.or_else(|| match (name, version) {
        (Some(n), Some(v)) => Some(format!("{n} {v}")),
        (Some(n), None) => Some(n),
        _ => None,
    })
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn parse_ffmpeg_version(text: &str) -> Option<String> {
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    let rest = line.strip_prefix("ffmpeg version ").unwrap_or(line);
    Some(rest.split_whitespace().next().unwrap_or(rest).to_string())
}

fn parse_ffmpeg_encoders(text: &str) -> (Vec<&'static str>, Vec<&'static str>, Vec<&'static str>) {
    let mut nvenc = Vec::new();
    let mut vaapi = Vec::new();
    let mut software = Vec::new();

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(flags) = parts.next() else {
            continue;
        };
        if !flags.starts_with('V') {
            continue;
        }
        let Some(name) = parts.next() else {
            continue;
        };
        let (target, label) = match name {
            "h264_nvenc" => (&mut nvenc, "h264"),
            "hevc_nvenc" => (&mut nvenc, "hevc"),
            "av1_nvenc" => (&mut nvenc, "av1"),
            "h264_vaapi" => (&mut vaapi, "h264"),
            "hevc_vaapi" => (&mut vaapi, "hevc"),
            "av1_vaapi" => (&mut vaapi, "av1"),
            "libx264" => (&mut software, "libx264"),
            "libx265" => (&mut software, "libx265"),
            _ => continue,
        };
        if !target.contains(&label) {
            target.push(label);
        }
    }
    (nvenc, vaapi, software)
}

fn parse_pipewire_version(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(ver) = trimmed.rsplit("libpipewire ").next()
            && trimmed.contains("libpipewire ")
        {
            return Some(ver.trim().to_string());
        }
    }
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn parse_portal_interfaces(text: &str) -> PortalInfo {
    PortalInfo {
        screencast: text.contains("org.freedesktop.portal.ScreenCast"),
        global_shortcuts: text.contains("org.freedesktop.portal.GlobalShortcuts"),
        note: None,
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (!stdout.trim().is_empty()).then_some(stdout)
}

fn join_or_none(items: &[&str]) -> String {
    if items.is_empty() {
        "none".into()
    } else {
        items.join(", ")
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "available" } else { "unavailable" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn parses_os_release() {
        let input = "NAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\nPRETTY_NAME=\"Ubuntu 26.04 LTS\"\n";
        assert_eq!(parse_os_release(input).as_deref(), Some("Ubuntu 26.04 LTS"));
    }

    #[test]
    fn parses_ffmpeg_version_and_encoders() {
        let ver = "ffmpeg version 8.0.1 Copyright (c) 2000-2025\nbuilt with gcc 15\n";
        assert_eq!(parse_ffmpeg_version(ver).as_deref(), Some("8.0.1"));

        let enc = "\
 V....D libx264              libx264 H.264 / AVC
 V..... h264_nvenc           NVIDIA NVENC H.264 encoder
 V..... hevc_vaapi           H.265/HEVC (VAAPI)
 A..... libopus              libopus Opus
";
        let (nvenc, vaapi, sw) = parse_ffmpeg_encoders(enc);
        assert_eq!(nvenc, vec!["h264"]);
        assert_eq!(vaapi, vec!["hevc"]);
        assert_eq!(sw, vec!["libx264"]);
    }

    #[test]
    fn parses_pipewire_version() {
        let out = "pipewire\nCompiled with libpipewire 1.4.1\nLinked with libpipewire 1.4.1\n";
        assert_eq!(parse_pipewire_version(out).as_deref(), Some("1.4.1"));
    }

    #[test]
    fn parses_portal_interfaces() {
        let busctl_out = "org.freedesktop.portal.ScreenCast interface -\n";
        let info = parse_portal_interfaces(busctl_out);
        assert!(info.screencast);
        assert!(!info.global_shortcuts);
    }

    #[test]
    fn checks_global_shortcuts_backend_from_portals_conf() {
        let dir = tempfile::tempdir().unwrap();
        let conf_dir = dir.path().join("conf");
        let other_dir = dir.path().join("other");
        let portal_dir = dir.path().join("portals");
        for d in [&conf_dir, &other_dir, &portal_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            conf_dir.join("sway-portals.conf"),
            "[preferred]\ndefault=gtk\norg.freedesktop.impl.portal.ScreenCast=wlr\n",
        )
        .unwrap();
        std::fs::write(
            other_dir.join("kde-portals.conf"),
            "[preferred]\ndefault=kde\n",
        )
        .unwrap();
        std::fs::write(conf_dir.join("portals.conf"), "[preferred]\ndefault=kde\n").unwrap();
        std::fs::write(
            portal_dir.join("gtk.portal"),
            "[portal]\nInterfaces=org.freedesktop.impl.portal.FileChooser;\n",
        )
        .unwrap();
        std::fs::write(
            portal_dir.join("kde.portal"),
            "[portal]\nInterfaces=org.freedesktop.impl.portal.GlobalShortcuts;\n",
        )
        .unwrap();

        let confs = [conf_dir.clone(), other_dir.clone()];
        let ports = [portal_dir.clone()];
        let check =
            |desktop| backend_supports_interface_in(desktop, IMPL_GLOBAL_SHORTCUTS, &confs, &ports);
        assert_eq!(check("sway"), Some(false));
        // A name file in a later dir wins over `portals.conf` in an earlier dir.
        assert_eq!(check("KDE"), Some(true));
        assert_eq!(check("unknown:sway"), Some(false));
        assert_eq!(check("GNOME"), Some(true));
        assert_eq!(
            backend_supports_interface_in("sway", IMPL_GLOBAL_SHORTCUTS, &[], &ports),
            None
        );
    }

    #[test]
    fn wildcard_backend_needs_one_portal_file_with_the_interface() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("portals.conf"), "[preferred]\ndefault=*\n").unwrap();
        let portals = dir.path().join("portals");
        std::fs::create_dir_all(&portals).unwrap();
        std::fs::write(
            portals.join("gtk.portal"),
            "[portal]\nInterfaces=org.freedesktop.impl.portal.FileChooser;\n",
        )
        .unwrap();
        let confs = [dir.path().to_path_buf()];
        let ports = [portals.clone()];
        assert_eq!(
            backend_supports_interface_in("x", IMPL_GLOBAL_SHORTCUTS, &confs, &ports),
            Some(false)
        );
        std::fs::write(
            portals.join("kde.portal"),
            "[portal]\nInterfaces=org.freedesktop.impl.portal.GlobalShortcuts;\n",
        )
        .unwrap();
        assert_eq!(
            backend_supports_interface_in("x", IMPL_GLOBAL_SHORTCUTS, &confs, &ports),
            Some(true)
        );
    }

    #[test]
    fn builds_the_xdg_portal_dir_lists() {
        let env = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some("/c".to_string()),
            "XDG_CONFIG_DIRS" => Some("/e1:/e2".to_string()),
            "XDG_DATA_DIRS" => Some("/d1:/d2".to_string()),
            "HOME" => Some("/h".to_string()),
            _ => None,
        };
        let want: Vec<PathBuf> = ["/c", "/e1", "/e2", "/etc", "/h/.local/share", "/d1", "/d2"]
            .iter()
            .map(|d| PathBuf::from(d).join("xdg-desktop-portal"))
            .collect();
        assert_eq!(portal_conf_dirs(&env), want);
        assert_eq!(
            portal_backend_dirs(&env),
            [
                PathBuf::from("/d1/xdg-desktop-portal/portals"),
                PathBuf::from("/d2/xdg-desktop-portal/portals")
            ]
        );
        let none = |k: &str| (k == "HOME").then(|| "/h".to_string());
        let dirs = portal_conf_dirs(&none);
        assert_eq!(dirs[0], PathBuf::from("/h/.config/xdg-desktop-portal"));
        assert_eq!(dirs[1], PathBuf::from("/etc/xdg/xdg-desktop-portal"));
        assert!(dirs.contains(&PathBuf::from("/usr/share/xdg-desktop-portal")));
    }

    #[test]
    fn finds_the_gnome_provider_in_bus_names() {
        let busctl =
            "NAME  PID PROCESS\norg.gnome.Settings.GlobalShortcutsProvider - - (activatable)\n";
        assert!(bus_names_contain(busctl, GNOME_SHORTCUTS_PROVIDER));
        let gdbus = "(['org.freedesktop.DBus', 'org.gnome.Settings'],)";
        assert!(!bus_names_contain(gdbus, GNOME_SHORTCUTS_PROVIDER));
    }

    #[test]
    fn finds_a_gnome_key_conflict() {
        let text = "org.gnome.desktop.wm.keybindings toggle-maximized ['<Alt>F10']\n\
                    org.gnome.desktop.wm.keybindings close ['<Alt>F4']\n\
                    org.gnome.desktop.wm.keybindings switch-windows ['<Super>Tab', '<Alt>Tab']\n\
                    org.gnome.desktop.wm.keybindings maximize @as []\n\
                    org.gnome.settings-daemon.plugins.media-keys screenshot ['<Primary><Shift>s']\n";
        let find = |k| find_gnome_conflict(text, k);
        assert_eq!(
            find("Alt+F10").as_deref(),
            Some("org.gnome.desktop.wm.keybindings toggle-maximized")
        );
        assert_eq!(find("alt+f10").as_deref(), find("Alt+F10").as_deref());
        assert_eq!(find("Alt+F9"), None);
        assert_eq!(find("F10"), None);
        assert_eq!(
            find("Ctrl+Shift+S").as_deref(),
            Some("org.gnome.settings-daemon.plugins.media-keys screenshot")
        );
        assert_eq!(
            find("Super+Tab").as_deref(),
            Some("org.gnome.desktop.wm.keybindings switch-windows")
        );
        assert_eq!(find("Alt+"), None);
        assert_eq!(
            normalize_accel("<Mod4><Ctrl>x"),
            normalize_accel("Super+Control+X")
        );
    }

    #[test]
    fn formats_global_shortcuts_per_desktop() {
        let f = format_global_shortcuts;
        assert_eq!(f(true, Some(true), None, "KDE"), "available");
        assert_eq!(f(true, None, None, "KDE"), "available");
        assert_eq!(f(true, Some(false), None, "sway"), "not supported by sway");
        assert_eq!(f(false, None, None, "sway"), "not supported by sway");
        assert_eq!(f(false, None, None, "unknown"), "unavailable");
        assert_eq!(
            f(true, Some(true), Some(false), "ubuntu:GNOME"),
            "needs gnome-control-center"
        );
        assert_eq!(f(true, Some(true), Some(true), "GNOME"), "available");
        assert_eq!(
            f(true, Some(true), None, "Hyprland"),
            "available (needs a global bind in hyprland.conf)"
        );
    }

    #[test]
    fn probes_drm_with_driver_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let card0 = dir.path().join("card0/device");
        std::fs::create_dir_all(&card0).unwrap();
        std::fs::write(card0.join("vendor"), "0x10de\n").unwrap();
        std::fs::write(card0.join("device"), "0x1f08\n").unwrap();
        let driver_target = dir.path().join("drivers/nvidia");
        std::fs::create_dir_all(&driver_target).unwrap();
        symlink(&driver_target, card0.join("driver")).unwrap();

        let entries = probe_drm_with_drivers(dir.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].card, "card0");
        assert_eq!(entries[0].gpu.pci_id(), "10de:1f08");
        assert_eq!(entries[0].driver.as_deref(), Some("nvidia"));
    }

    #[test]
    fn paste_ready_report_contains_all_sections_and_no_personal_data() {
        let report = DoctorReport {
            revry_version: "0.1.0".into(),
            distro: "CachyOS".into(),
            kernel: "7.3.8-1-cachyos".into(),
            desktop: "KDE".into(),
            session: "wayland".into(),
            gpus: vec!["card0: 10de:1f08 (nvidia)".into()],
            profile: "nvidia/turing (hevc, vbr)".into(),
            encoder_backend: "nvenc".into(),
            ffmpeg_version: "8.0.1".into(),
            ffmpeg_nvenc: "h264, hevc".into(),
            ffmpeg_vaapi: "none".into(),
            ffmpeg_software: "libx264, libx265".into(),
            pipewire_version: "1.4.1".into(),
            portal_screencast: "available".into(),
            portal_global_shortcuts: "available".into(),
            daemon_status: "not running".into(),
        };
        let text = report.format_paste_ready();
        assert!(text.contains("Revry: 0.1.0"));
        assert!(text.contains("Portals: ScreenCast=available, GlobalShortcuts=available"));
        assert!(!text.contains("/home/"));
    }
}
