use std::fmt::Write as _;
use std::path::Path;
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
            yes_no(portals.global_shortcuts).into(),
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
