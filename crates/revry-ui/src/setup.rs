//! Rules of the first-launch wizard and the settings (pure). The views in
//! `ui/wizard.rs` and `ui/settings.rs` call these functions, so unit tests
//! cover the rules without a window.

use std::path::Path;

use revry_core::ipc::DaemonInfo;
use revry_core::profile::{GpuProfile, Vendor};
use revry_core::{CaptureMode, Config, ContainerKind, HotkeyConfig};

/// The cards of the first-launch wizard (spec section 3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Capture,
    Audio,
    Gpu,
    Keys,
    Cloud,
    Updates,
}

impl Step {
    pub const ALL: [Self; 6] = [
        Self::Capture,
        Self::Audio,
        Self::Gpu,
        Self::Keys,
        Self::Cloud,
        Self::Updates,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Capture => "Capture",
            Self::Audio => "Audio tracks",
            Self::Gpu => "GPU and clip folder",
            Self::Keys => "Save key and sound",
            Self::Cloud => "Cloud and NAS",
            Self::Updates => "Updates",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn next(self) -> Option<Self> {
        Self::ALL.get(self.index() + 1).copied()
    }

    pub fn prev(self) -> Option<Self> {
        self.index().checked_sub(1).map(|i| Self::ALL[i])
    }

    pub fn is_last(self) -> bool {
        self.next().is_none()
    }
}

/// Why the wizard cannot leave `step`, if it cannot. The text goes into the
/// tooltip of the disabled Next button.
pub fn step_block(step: Step, config: &Config) -> Option<&'static str> {
    match step {
        Step::Capture => match &config.capture {
            CaptureMode::Allowlist { apps } if apps.is_empty() => {
                Some("Add at least one app, or choose Desktop.")
            }
            _ => None,
        },
        Step::Gpu if config.save_dir.as_os_str().is_empty() => {
            Some("Choose a folder for your clips.")
        }
        Step::Keys if parse_hotkey(&config.hotkey.save_clip).is_err() => {
            Some("Set a save key first.")
        }
        _ => None,
    }
}

/// The wizard shows on first launch only: when `config.toml` does not
/// exist yet. A config that does not parse is not a first launch.
pub fn is_first_launch(config_path: &Path) -> bool {
    !config_path.exists()
}

/// Add an app to the allowlist. Returns the reason if the name is not
/// usable.
pub fn add_app(apps: &mut Vec<String>, name: &str) -> Result<(), &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Type the process name of the app, for example cs2.");
    }
    if name.contains('/') {
        return Err("Type the process name, not a path.");
    }
    if apps.iter().any(|a| a.eq_ignore_ascii_case(name)) {
        return Err("This app is already in the list.");
    }
    apps.push(name.to_string());
    Ok(())
}

/// Settings categories. The sidebar of the settings page lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Recording,
    Capture,
    Audio,
    Saving,
    Cloud,
    Appearance,
    About,
}

impl Category {
    pub const ALL: [Self; 7] = [
        Self::Recording,
        Self::Capture,
        Self::Audio,
        Self::Saving,
        Self::Cloud,
        Self::Appearance,
        Self::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Recording => "Recording",
            Self::Capture => "Capture",
            Self::Audio => "Audio",
            Self::Saving => "Saving and keys",
            Self::Cloud => "Cloud and NAS",
            Self::Appearance => "Appearance",
            Self::About => "About",
        }
    }

    /// True when the category writes `config.toml` (and so has the
    /// Recommended reset). Cloud lives in `rclone.conf`, Appearance in
    /// `ui.toml` and About has no values to reset.
    pub fn in_config(self) -> bool {
        !matches!(self, Self::Cloud | Self::Appearance | Self::About)
    }
}

/// Load the recommended values of one category into `config`. Recording
/// goes back to the values of the GPU profile.
pub fn reset_recommended(category: Category, config: &mut Config) {
    let d = Config::default();
    match category {
        Category::Recording => {
            config.profile = None;
            config.buffer_seconds = None;
            config.encode = Default::default();
        }
        Category::Capture => config.capture = d.capture,
        Category::Audio => config.audio_split = d.audio_split,
        Category::Saving => {
            config.container = d.container;
            config.save_cue = d.save_cue;
            config.notify = d.notify;
            config.hotkey = HotkeyConfig::default();
        }
        Category::Cloud | Category::Appearance | Category::About => {}
    }
}

/// True when `config` already has the recommended values of `category`.
pub fn is_recommended(category: Category, config: &Config) -> bool {
    let mut reset = config.clone();
    reset_recommended(category, &mut reset);
    reset == *config
}

/// Buffer lengths of the simple control, in seconds.
pub const BUFFER_CHOICES: [u32; 5] = [15, 30, 60, 120, 300];
/// Frame rates of the simple control.
pub const FPS_CHOICES: [u32; 3] = [30, 60, 120];

/// The quality steps of the simple control. The value is a CQP or VBR
/// target quality: lower is better and bigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    High,
    Balanced,
    Small,
}

impl Quality {
    pub const ALL: [Self; 3] = [Self::High, Self::Balanced, Self::Small];

    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High",
            Self::Balanced => "Balanced",
            Self::Small => "Small",
        }
    }

    /// The config value for this step. Balanced is the profile value, so
    /// it writes no override.
    pub fn value(self, base: u32) -> Option<u32> {
        match self {
            Self::High => Some(base.saturating_sub(QUALITY_HIGH)),
            Self::Balanced => None,
            Self::Small => Some(base + QUALITY_SMALL),
        }
    }

    /// The step that a config value shows. `None` for a custom value.
    pub fn of(value: Option<u32>, base: u32) -> Option<Self> {
        match value {
            None => Some(Self::Balanced),
            Some(v) => Self::ALL
                .into_iter()
                .find(|q| q.value(base).unwrap_or(base) == v),
        }
    }
}

/// High quality is this much below the profile value.
const QUALITY_HIGH: u32 = 4;
/// Small files are this much above the profile value.
const QUALITY_SMALL: u32 = 6;
/// The quality value when no profile is known (the encoder default QP).
pub const DEFAULT_QUALITY: u32 = 22;

/// The quality value of a profile: its CQP value, else its VBR target.
pub fn base_quality(profile: Option<&GpuProfile>) -> u32 {
    profile
        .and_then(|p| p.recommended.cqp_value.or(p.recommended.target_quality))
        .unwrap_or(DEFAULT_QUALITY)
}

/// Choices of the advanced encoder controls: (config value, label).
pub const CODECS: [(&str, &str); 3] = [("h264", "H.264"), ("hevc", "HEVC"), ("av1", "AV1")];
pub const RATE_CONTROLS: [(&str, &str); 3] = [("cqp", "CQP"), ("vbr", "VBR"), ("cbr", "CBR")];
pub const NVENC_PRESETS: [&str; 7] = ["p1", "p2", "p3", "p4", "p5", "p6", "p7"];
/// Limits of the advanced number fields.
pub const QUALITY_RANGE: (u32, u32) = (1, 51);
pub const BITRATE_RANGE: (u32, u32) = (1_000, 200_000);
pub const BFRAMES_MAX: u32 = 4;
pub const GOP_RANGE: (u32, u32) = (1, 10);
/// Replay length in seconds: 5 s to 30 min.
pub const BUFFER_RANGE: (u32, u32) = (5, 1800);
/// Frame rate in frames per second.
pub const FPS_RANGE: (u32, u32) = (1, 240);

/// Read a replay length: seconds (`90`) or minutes and seconds (`1:30`).
pub fn parse_length(text: &str) -> Option<u32> {
    let t = text.trim();
    let whole = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    match t.split_once(':') {
        Some((m, s)) => {
            let (m, s) = (whole(m)?, whole(s)?);
            (s < 60).then(|| m.checked_mul(60)?.checked_add(s))?
        }
        None => whole(t),
    }
}

/// The video bitrate of the encode in kbit/s, or `None` when it is not
/// fixed: CQP has no bitrate. Without a GPU profile only the overrides
/// count.
pub fn video_bitrate_kbps(
    profile: Option<&GpuProfile>,
    over: &revry_core::config::EncodeOverrides,
) -> Option<u32> {
    let (rate_control, kbps) = match profile {
        Some(p) => {
            let mut rec = p.recommended.clone();
            over.apply(&mut rec);
            (rec.rate_control, rec.average_bitrate)
        }
        None => (over.rate_control.clone()?, over.bitrate_kbps),
    };
    if rate_control.eq_ignore_ascii_case("cqp") {
        return None;
    }
    kbps.filter(|b| *b > 0)
}

/// RAM that the video of the buffer needs, as text: `About 90 MB at 12 Mbit/s`.
pub fn buffer_ram_text(kbps: u32, seconds: u32) -> String {
    let mb = f64::from(kbps) * f64::from(seconds) / 8000.0;
    let size = if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0)
    } else {
        format!("{mb:.0} MB")
    };
    let rate = f64::from(kbps) / 1000.0;
    format!("About {size} of video at {rate:.1} Mbit/s.")
}

/// What the UI knows about the GPU: from the daemon (`Info`), else from
/// its own probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuReport {
    /// PCI id `vendor:device`.
    pub gpu: Option<String>,
    pub vendor: Option<Vendor>,
    pub recommended: Option<GpuProfile>,
    pub error: Option<String>,
}

impl From<&DaemonInfo> for GpuReport {
    fn from(info: &DaemonInfo) -> Self {
        Self {
            gpu: info.gpu.clone(),
            vendor: info.vendor,
            recommended: info.recommended.clone(),
            error: info.profile_error.clone(),
        }
    }
}

/// Probe the GPU in the UI process, for the wizard when no daemon runs.
/// The same steps as the daemon: PCI ids, the live encoder probe (it opens
/// and closes a small encoder), the profile pick and the B-frame limit.
pub fn probe_gpu() -> GpuReport {
    let gpus = revry_core::gpu::probe_drm(Path::new("/sys/class/drm"));
    let picked = revry_core::gpu::pick_gpu(&gpus).copied();
    let vendor = picked.and_then(|g| g.vendor());
    let caps = vendor.and_then(revry_encode::probe);
    let set = revry_core::ProfileSet::builtin();
    let recommended = revry_core::gpu::resolve_profile(&set, &gpus, None, caps.as_ref()).map(|p| {
        let mut p = p.clone();
        if let Some(c) = &caps {
            p.recommended.b_frames = revry_core::effective_b_frames(&p, c.max_bframes);
        }
        p
    });
    let error = recommended.is_none().then(|| {
        "No supported GPU found. Revry needs an NVIDIA (GTX 16 or newer), AMD (RX 5000 or \
         newer) or Intel GPU with a hardware encoder."
            .to_string()
    });
    GpuReport {
        gpu: picked.map(|g| g.pci_id()),
        vendor,
        recommended,
        error,
    }
}

pub fn vendor_label(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Nvidia => "NVIDIA",
        Vendor::Amd => "AMD",
        Vendor::Intel => "Intel",
    }
}

/// A readable name of a profile generation.
pub fn generation_label(generation: &str) -> String {
    match generation {
        "volta_tu117" => "GTX 1650 class (TU117)".into(),
        "turing" => "Turing (RTX 20, GTX 16)".into(),
        "ampere" => "Ampere (RTX 30)".into(),
        "ada" => "Ada (RTX 40 or newer)".into(),
        "rdna1" => "RDNA 1 (RX 5000)".into(),
        "rdna2" => "RDNA 2 (RX 6000)".into(),
        "rdna3" => "RDNA 3 (RX 7000)".into(),
        "rdna4" => "RDNA 4 (RX 9000)".into(),
        "qsv" => "Quick Sync".into(),
        other => other.to_string(),
    }
}

/// Label of a codec value.
pub fn codec_label(codec: &str) -> &str {
    CODECS
        .iter()
        .find(|(v, _)| v.eq_ignore_ascii_case(codec))
        .map_or(codec, |(_, l)| l)
}

/// One line with the recording values of a profile.
pub fn profile_summary(p: &GpuProfile) -> String {
    let r = &p.recommended;
    let rc = r.rate_control.to_ascii_uppercase();
    let quality = r
        .cqp_value
        .or(r.target_quality)
        .map_or(String::new(), |q| format!(" {q}"));
    format!(
        "{} · {rc}{quality} · {} fps · {} s buffer",
        codec_label(&r.codec),
        r.fps,
        r.buffer_seconds
    )
}

/// Capture mode labels for the summary of the wizard.
pub fn capture_summary(mode: &CaptureMode) -> String {
    match mode {
        CaptureMode::Desktop { monitor } if monitor == "active" => {
            "Desktop, the active monitor".into()
        }
        CaptureMode::Desktop { monitor } => format!("Desktop, monitor {monitor}"),
        CaptureMode::Allowlist { apps } => format!("While {} runs", apps.join(", ")),
        CaptureMode::Manual => "Manual".into(),
    }
}

pub fn container_label(c: ContainerKind) -> &'static str {
    match c {
        ContainerKind::Mkv => "MKV",
        ContainerKind::Mp4 => "MP4",
    }
}

/// Keys that the daemon can bind (see `revry-daemon` `hotkey.rs`).
const NAMED_KEYS: [&str; 6] = ["Space", "Print", "Pause", "Insert", "Home", "End"];

/// The key name of the daemon format for a key name of GPUI.
fn daemon_key(key: &str) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    if lower.len() == 1 && lower.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(lower.to_ascii_uppercase());
    }
    if let Some(n) = lower.strip_prefix('f')
        && let Ok(n) = n.parse::<u8>()
        && (1..=24).contains(&n)
    {
        return Some(format!("F{n}"));
    }
    let lower = if lower == "printscreen" {
        "print".to_string()
    } else {
        lower
    };
    NAMED_KEYS
        .iter()
        .find(|n| n.eq_ignore_ascii_case(&lower))
        .map(|n| n.to_string())
}

/// Modifier state of a recorded key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

impl Mods {
    fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.logo
    }
}

/// The hotkey text (for example `Alt+F10`) of a recorded key. Returns the
/// reason when the daemon cannot bind it.
pub fn hotkey_text(mods: Mods, key: &str) -> Result<String, &'static str> {
    let key = daemon_key(key).ok_or(
        "Revry cannot bind this key. Use a letter, a digit, F1 to F24, Space, Print, Pause, \
         Insert, Home or End.",
    )?;
    let free = key.starts_with('F') && key.len() > 1 || key == "Print" || key == "Pause";
    if !mods.any() && !free {
        return Err("Add Ctrl, Alt, Shift or Super, so the key does not block typing.");
    }
    let mut parts: Vec<&str> = Vec::new();
    for (on, name) in [
        (mods.ctrl, "Ctrl"),
        (mods.alt, "Alt"),
        (mods.shift, "Shift"),
        (mods.logo, "Super"),
    ] {
        if on {
            parts.push(name);
        }
    }
    parts.push(&key);
    Ok(parts.join("+"))
}

/// Parse a hotkey text like the daemon does. Returns the parts for the key
/// caps.
pub fn parse_hotkey(text: &str) -> Result<Vec<String>, &'static str> {
    let parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let Some((key, mods)) = parts.split_last() else {
        return Err("No key is set.");
    };
    let mut out = Vec::new();
    for m in mods {
        let name = match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "Ctrl",
            "alt" => "Alt",
            "shift" => "Shift",
            "super" | "logo" | "meta" | "win" => "Super",
            _ => return Err("The key has an unknown modifier."),
        };
        out.push(name.to_string());
    }
    out.push(daemon_key(key).ok_or("The key is not one that Revry can bind.")?);
    Ok(out)
}

/// The desktop session of the UI. The GlobalShortcuts portal owns the key
/// on Wayland, so the key recorder works only on X11.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    Wayland,
    X11,
}

impl Session {
    pub fn detect() -> Self {
        let set = |n: &str| std::env::var_os(n).is_some_and(|v| !v.is_empty());
        if set("WAYLAND_DISPLAY") {
            Self::Wayland
        } else {
            Self::X11
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn steps_walk_in_order() {
        assert_eq!(Step::Capture.prev(), None);
        assert_eq!(Step::Capture.next(), Some(Step::Audio));
        assert_eq!(Step::Cloud.next(), Some(Step::Updates));
        assert_eq!(Step::Updates.next(), None);
        assert!(Step::Updates.is_last());
        assert_eq!(Step::Updates.prev(), Some(Step::Cloud));
        let walked: Vec<Step> = std::iter::successors(Some(Step::Capture), |s| s.next()).collect();
        assert_eq!(walked, Step::ALL);
    }

    #[test]
    fn step_rules_block_until_fixed() {
        let mut c = Config::default();
        assert_eq!(step_block(Step::Capture, &c), None);
        c.capture = CaptureMode::Allowlist { apps: Vec::new() };
        assert!(step_block(Step::Capture, &c).is_some());
        if let CaptureMode::Allowlist { apps } = &mut c.capture {
            add_app(apps, "cs2").unwrap();
        }
        assert_eq!(step_block(Step::Capture, &c), None);
        c.save_dir = PathBuf::new();
        assert!(step_block(Step::Gpu, &c).is_some());
        c.hotkey.save_clip = "Alt+".into();
        assert!(step_block(Step::Keys, &c).is_some());
        assert_eq!(step_block(Step::Audio, &c), None);
        assert_eq!(step_block(Step::Cloud, &c), None);
    }

    #[test]
    fn first_launch_is_a_missing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revry/config.toml");
        assert!(is_first_launch(&path));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not toml [").unwrap();
        assert!(!is_first_launch(&path));
    }

    #[test]
    fn allowlist_names_are_checked() {
        let mut apps = Vec::new();
        assert!(add_app(&mut apps, "  ").is_err());
        assert!(add_app(&mut apps, "/usr/bin/cs2").is_err());
        add_app(&mut apps, " cs2 ").unwrap();
        assert!(add_app(&mut apps, "CS2").is_err());
        add_app(&mut apps, "dota2").unwrap();
        assert_eq!(apps, ["cs2", "dota2"]);
    }

    #[test]
    fn recommended_resets_one_category() {
        let mut c = Config {
            buffer_seconds: Some(30),
            profile: Some("ada".into()),
            audio_split: false,
            save_cue: false,
            ..Config::default()
        };
        c.encode.fps = Some(30);
        assert!(!is_recommended(Category::Recording, &c));
        reset_recommended(Category::Recording, &mut c);
        assert!(is_recommended(Category::Recording, &c));
        assert_eq!(c.encode, Default::default());
        // Other categories keep their values.
        assert!(!c.audio_split && !c.save_cue);
        reset_recommended(Category::Audio, &mut c);
        assert!(c.audio_split && !c.save_cue);
        assert!(is_recommended(Category::Cloud, &c));
    }

    #[test]
    fn lengths_parse_as_seconds_or_minutes() {
        assert_eq!(parse_length("90"), Some(90));
        assert_eq!(parse_length(" 1:30 "), Some(90));
        assert_eq!(parse_length("0:05"), Some(5));
        assert_eq!(parse_length("30:00"), Some(1800));
        assert_eq!(parse_length("1:75"), None);
        assert_eq!(parse_length("1:"), None);
        assert_eq!(parse_length(":30"), None);
        assert_eq!(parse_length("-5"), None);
        assert_eq!(parse_length("1:2:3"), None);
        assert_eq!(parse_length("abc"), None);
        assert_eq!(parse_length(""), None);
    }

    #[test]
    fn buffer_estimate_needs_a_bitrate() {
        assert_eq!(
            buffer_ram_text(12_000, 60),
            "About 90 MB of video at 12.0 Mbit/s."
        );
        assert_eq!(
            buffer_ram_text(50_000, 1800),
            "About 11.2 GB of video at 50.0 Mbit/s."
        );
        let set = revry_core::ProfileSet::builtin();
        let p = set.profiles().first();
        let mut over = revry_core::config::EncodeOverrides {
            rate_control: Some("cqp".into()),
            bitrate_kbps: Some(10_000),
            ..Default::default()
        };
        assert_eq!(video_bitrate_kbps(p, &over), None);
        over.rate_control = Some("vbr".into());
        assert_eq!(video_bitrate_kbps(p, &over), Some(10_000));
        assert_eq!(video_bitrate_kbps(None, &over), Some(10_000));
        over.rate_control = None;
        assert_eq!(video_bitrate_kbps(None, &over), None);
    }

    #[test]
    fn quality_steps_map_to_values() {
        assert_eq!(Quality::Balanced.value(22), None);
        assert_eq!(Quality::High.value(22), Some(18));
        assert_eq!(Quality::Small.value(22), Some(28));
        assert_eq!(Quality::of(None, 22), Some(Quality::Balanced));
        assert_eq!(Quality::of(Some(22), 22), Some(Quality::Balanced));
        assert_eq!(Quality::of(Some(18), 22), Some(Quality::High));
        assert_eq!(Quality::of(Some(25), 22), None);
        assert_eq!(base_quality(None), DEFAULT_QUALITY);
    }

    #[test]
    fn hotkeys_match_the_daemon_format() {
        let alt = Mods {
            alt: true,
            ..Mods::default()
        };
        assert_eq!(hotkey_text(alt, "f10").unwrap(), "Alt+F10");
        let all = Mods {
            ctrl: true,
            alt: true,
            shift: true,
            logo: true,
        };
        assert_eq!(hotkey_text(all, "s").unwrap(), "Ctrl+Alt+Shift+Super+S");
        assert_eq!(hotkey_text(Mods::default(), "f9").unwrap(), "F9");
        assert!(hotkey_text(Mods::default(), "s").is_err());
        assert!(hotkey_text(alt, "tab").is_err());
        assert_eq!(hotkey_text(alt, "printscreen").unwrap(), "Alt+Print");
        assert_eq!(parse_hotkey("Alt+F10").unwrap(), ["Alt", "F10"]);
        assert_eq!(
            parse_hotkey("ctrl+shift+s").unwrap(),
            ["Ctrl", "Shift", "S"]
        );
        assert!(parse_hotkey("Hyper+F1").is_err());
        assert!(parse_hotkey("Alt+").is_err());
    }

    #[test]
    fn labels_read_well() {
        assert_eq!(generation_label("turing"), "Turing (RTX 20, GTX 16)");
        assert_eq!(generation_label("x"), "x");
        let set = revry_core::ProfileSet::builtin();
        let p = set
            .profiles()
            .iter()
            .find(|p| p.architecture.generation == "turing")
            .unwrap();
        assert_eq!(profile_summary(p), "HEVC · CQP 22 · 60 fps · 60 s buffer");
    }
}
