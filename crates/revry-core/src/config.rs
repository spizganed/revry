//! User config: `$XDG_CONFIG_HOME/revry/config.toml`.
//!
//! A missing file gives the defaults. A missing key gives its default.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table};

use crate::profile::Recommended;

/// What the daemon captures, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum CaptureMode {
    /// Buffer one monitor all the time.
    Desktop {
        /// X11 monitor: `active` (focused window's monitor) or a monitor
        /// number from 1. On Wayland the portal dialog chooses the monitor.
        #[serde(default = "default_monitor")]
        monitor: String,
    },
    /// Buffer only while an app from `apps` runs. Names are process names
    /// (`/proc/<pid>/comm` or the base name of the executable).
    Allowlist {
        #[serde(default)]
        apps: Vec<String>,
    },
    /// Buffer only after `revry resume` (or the tray or hotkey).
    Manual,
}

fn default_monitor() -> String {
    "active".into()
}

impl Default for CaptureMode {
    fn default() -> Self {
        Self::Desktop {
            monitor: default_monitor(),
        }
    }
}

/// Clip container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerKind {
    #[default]
    Mkv,
    /// Fragmented MP4.
    Mp4,
}

impl ContainerKind {
    /// File extension without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
        }
    }
}

/// Global hotkey settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    /// Save-clip key, for example `Alt+F10`.
    pub save_clip: String,
    /// Read keys from `/dev/input/event*`. The user must be in the
    /// `input` group. Off by default.
    pub evdev: bool,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            save_clip: "Alt+F10".into(),
            evdev: false,
        }
    }
}

/// Encoder settings that replace the GPU profile `[recommended]` values.
/// A key that is not set keeps the profile value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodeOverrides {
    /// `h264`, `hevc` or `av1`.
    pub codec: Option<String>,
    /// `cqp`, `vbr` or `cbr`.
    pub rate_control: Option<String>,
    /// CQP value (rate control `cqp`) or VBR target quality. Lower is better.
    pub quality: Option<u32>,
    /// Average bitrate in kbit/s for VBR and CBR.
    pub bitrate_kbps: Option<u32>,
    /// NVENC preset `p1` to `p7`. VA-API ignores it.
    pub preset: Option<String>,
    pub b_frames: Option<u32>,
    pub keyframe_interval_sec: Option<u32>,
    pub fps: Option<u32>,
}

impl EncodeOverrides {
    /// True when no value is set.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Write the set values into `rec`. `quality` goes to `cqp_value` when
    /// the resulting rate control is `cqp`, else to `target_quality`.
    pub fn apply(&self, rec: &mut Recommended) {
        if let Some(v) = &self.codec {
            rec.codec.clone_from(v);
        }
        if let Some(v) = &self.rate_control {
            rec.rate_control.clone_from(v);
        }
        if let Some(q) = self.quality {
            if rec.rate_control == "cqp" {
                rec.cqp_value = Some(q);
            } else {
                rec.target_quality = Some(q);
            }
        }
        if let Some(v) = self.bitrate_kbps {
            rec.average_bitrate = Some(v);
        }
        if let Some(v) = &self.preset {
            rec.nvenc_preset = Some(v.clone());
        }
        if let Some(v) = self.b_frames {
            rec.b_frames = v;
        }
        if let Some(v) = self.keyframe_interval_sec {
            rec.keyframe_interval_sec = v;
        }
        if let Some(v) = self.fps {
            rec.fps = v;
        }
    }
}

/// The valid range of `buffer_seconds` (1 s to 1 h).
pub const BUFFER_SECONDS: std::ops::RangeInclusive<u32> = 1..=3600;
/// The valid range of `encode.fps`.
pub const FPS: std::ops::RangeInclusive<u32> = 1..=240;
/// The valid range of `encode.keyframe_interval_sec`.
pub const KEYFRAME_INTERVAL_SEC: std::ops::RangeInclusive<u32> = 1..=60;

/// The user config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Clip folder. A leading `~/` means the home folder.
    pub save_dir: PathBuf,
    pub capture: CaptureMode,
    pub container: ContainerKind,
    /// Split app audio into the Game, Comms, Mic and Background tracks.
    pub audio_split: bool,
    pub hotkey: HotkeyConfig,
    /// Play a short chime when a clip is saved.
    pub save_cue: bool,
    /// Show a desktop notification when a clip is saved.
    pub notify: bool,
    /// Profile generation to use (for example `turing`). Empty: probe.
    pub profile: Option<String>,
    /// Replay length in seconds. Empty: the profile value.
    pub buffer_seconds: Option<u32>,
    /// Encoder values that replace the profile values.
    #[serde(skip_serializing_if = "EncodeOverrides::is_empty")]
    pub encode: EncodeOverrides,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            save_dir: PathBuf::from("~/Videos/Revry"),
            capture: CaptureMode::default(),
            container: ContainerKind::default(),
            audio_split: true,
            hotkey: HotkeyConfig::default(),
            save_cue: true,
            notify: false,
            profile: None,
            buffer_seconds: None,
            encode: EncodeOverrides::default(),
        }
    }
}

/// Config load error.
#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, std::io::Error),
    Parse(PathBuf, toml::de::Error),
    /// `save` found a file that is not valid TOML. It is not overwritten.
    Edit(PathBuf, toml_edit::TomlError),
    Write(PathBuf, std::io::Error),
    /// The file parses, but a value is out of its range.
    Invalid(PathBuf, String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "cannot read {}: {e}", p.display()),
            Self::Parse(p, e) => write!(f, "cannot parse {}: {e}", p.display()),
            Self::Edit(p, e) => write!(
                f,
                "cannot parse {} (not changed, fix it first): {e}",
                p.display()
            ),
            Self::Write(p, e) => write!(f, "cannot write {}: {e}", p.display()),
            Self::Invalid(p, e) => write!(f, "bad value in {}: {e}", p.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Parse TOML text.
    pub fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// Load `path`. A missing file gives the defaults. A value out of its
    /// range (see [`Config::validate`]) is an error.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let config = match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text).map_err(|e| ConfigError::Parse(path.into(), e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(ConfigError::Io(path.into(), e)),
        };
        config
            .validate()
            .map_err(|e| ConfigError::Invalid(path.into(), e))?;
        Ok(config)
    }

    /// Check the values that the encoder cannot use. An encoder that
    /// cannot open fails each pipeline start, and each start opens a new
    /// portal session.
    pub fn validate(&self) -> Result<(), String> {
        let range = |key: &str, v: Option<u32>, r: std::ops::RangeInclusive<u32>| match v {
            Some(v) if !r.contains(&v) => {
                Err(format!("{key} = {v} is not in {}..={}", r.start(), r.end()))
            }
            _ => Ok(()),
        };
        let one_of = |key: &str, v: &Option<String>, allowed: &[&str]| match v {
            Some(v) if !allowed.contains(&v.as_str()) => {
                Err(format!("{key} = {v:?} is not one of {allowed:?}"))
            }
            _ => Ok(()),
        };
        let e = &self.encode;
        range("buffer_seconds", self.buffer_seconds, BUFFER_SECONDS)?;
        range("encode.fps", e.fps, FPS)?;
        range(
            "encode.keyframe_interval_sec",
            e.keyframe_interval_sec,
            KEYFRAME_INTERVAL_SEC,
        )?;
        one_of("encode.codec", &e.codec, &["h264", "hevc", "av1"])?;
        one_of(
            "encode.rate_control",
            &e.rate_control,
            &["cqp", "vbr", "cbr"],
        )
    }

    /// Write the config to `path` and keep what the user wrote there:
    /// comments, key order and keys that Revry does not know. A key that
    /// Revry knows and that this config does not set is removed. A file
    /// that does not parse is not changed.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let write_err = |e| ConfigError::Write(path.into(), e);
        let old = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(ConfigError::Io(path.into(), e)),
        };
        let mut doc: DocumentMut = old.parse().map_err(|e| ConfigError::Edit(path.into(), e))?;
        let new_text = toml::to_string(self).map_err(|e| write_err(io::Error::other(e)))?;
        let new: DocumentMut = new_text
            .parse()
            .map_err(|e: toml_edit::TomlError| write_err(io::Error::other(e)))?;
        merge(doc.as_table_mut(), new.as_table(), "");

        let dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(write_err)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".config.toml.")
            .tempfile_in(dir)
            .map_err(write_err)?;
        io::Write::write_all(&mut tmp, doc.to_string().as_bytes()).map_err(write_err)?;
        tmp.persist(path).map_err(|e| write_err(e.error))?;
        Ok(())
    }

    /// `save_dir` with `~` expanded to `home`.
    pub fn save_dir_in(&self, home: Option<&Path>) -> PathBuf {
        expand_home(&self.save_dir, home)
    }

    /// `save_dir` with `~` expanded to `$HOME`.
    pub fn resolved_save_dir(&self) -> PathBuf {
        self.save_dir_in(home_dir().as_deref())
    }
}

/// The keys of each table that Revry writes. `save` removes these when the
/// config does not set them. `table` is the dotted name; "" is the root.
fn known_keys(table: &str) -> &'static [&'static str] {
    match table {
        "" => &[
            "save_dir",
            "capture",
            "container",
            "audio_split",
            "hotkey",
            "save_cue",
            "notify",
            "profile",
            "buffer_seconds",
            "encode",
        ],
        "capture" => &["mode", "monitor", "apps"],
        "hotkey" => &["save_clip", "evdev"],
        "encode" => &[
            "codec",
            "rate_control",
            "quality",
            "bitrate_kbps",
            "preset",
            "b_frames",
            "keyframe_interval_sec",
            "fps",
        ],
        _ => &[],
    }
}

/// Copy the keys of `new` into `old`. An equal value stays as the user
/// wrote it. A changed value keeps its comments. Known keys that `new` lacks
/// are removed; a table that this empties is removed too.
fn merge(old: &mut Table, new: &Table, name: &str) {
    let child = |key: &str| {
        if name.is_empty() {
            key.to_string()
        } else {
            format!("{name}.{key}")
        }
    };
    for (key, item) in new {
        match (old.get_mut(key), item) {
            (Some(Item::Table(o)), Item::Table(n)) => merge(o, n, &child(key)),
            (Some(Item::Value(o)), Item::Value(n)) => {
                if o.to_string().trim() != n.to_string().trim() {
                    let mut value = n.clone();
                    *value.decor_mut() = o.decor().clone();
                    *o = value;
                }
            }
            _ => {
                old.insert(key, item.clone());
            }
        }
    }
    for key in known_keys(name) {
        if new.contains_key(key) {
            continue;
        }
        if let Some(Item::Table(o)) = old.get_mut(key) {
            merge(o, &Table::new(), &child(key));
            if !o.is_empty() {
                continue;
            }
        }
        old.remove(key);
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// Config path: `$XDG_CONFIG_HOME/revry/config.toml`, else
/// `$HOME/.config/revry/config.toml`.
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("revry").join("config.toml")
}

/// Clip file name for a local time: `Revry_YYYY-MM-DD_HH-MM-SS.<ext>`.
pub fn clip_file_name(time: &jiff::civil::DateTime, container: ContainerKind) -> String {
    format!(
        "Revry_{}.{}",
        time.strftime("%Y-%m-%d_%H-%M-%S"),
        container.extension()
    )
}

/// Reserve a free clip path in `dir` for the current local time: create
/// the empty file with `create_new`, so two callers never get one path.
/// If the name is taken (two clips in one second), a `_2`, `_3`, ...
/// suffix is added. The caller writes the clip over the empty file and
/// removes it on failure.
pub fn reserve_clip_path(dir: &Path, container: ContainerKind) -> io::Result<PathBuf> {
    let now = jiff::Zoned::now().datetime();
    let name = clip_file_name(&now, container);
    let ext = container.extension();
    let stem = name.trim_end_matches(&format!(".{ext}"));
    for n in 1u32.. {
        let file = if n == 1 {
            name.clone()
        } else {
            format!("{stem}_{n}.{ext}")
        };
        let path = dir.join(file);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("the suffix loop only ends with a return")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.hotkey.save_clip, "Alt+F10");
        assert!(c.save_cue && c.audio_split && !c.notify && !c.hotkey.evdev);
        assert_eq!(c.container, ContainerKind::Mkv);
        assert_eq!(
            c.capture,
            CaptureMode::Desktop {
                monitor: "active".into()
            }
        );
    }

    #[test]
    fn parses_all_modes() {
        let c = Config::from_toml("[capture]\nmode = \"allowlist\"\napps = [\"cs2\", \"dota2\"]\n")
            .unwrap();
        assert_eq!(
            c.capture,
            CaptureMode::Allowlist {
                apps: vec!["cs2".into(), "dota2".into()]
            }
        );
        let c = Config::from_toml("[capture]\nmode = \"manual\"\n").unwrap();
        assert_eq!(c.capture, CaptureMode::Manual);
        let c = Config::from_toml("[capture]\nmode = \"desktop\"\nmonitor = \"2\"\n").unwrap();
        assert_eq!(
            c.capture,
            CaptureMode::Desktop {
                monitor: "2".into()
            }
        );
    }

    #[test]
    fn parses_other_keys() {
        let c = Config::from_toml(
            r#"
            save_dir = "/data/clips"
            container = "mp4"
            audio_split = false
            save_cue = false
            notify = true
            profile = "turing"
            buffer_seconds = 30
            [hotkey]
            save_clip = "Ctrl+Shift+S"
            evdev = true
            "#,
        )
        .unwrap();
        assert_eq!(c.save_dir, PathBuf::from("/data/clips"));
        assert_eq!(c.container, ContainerKind::Mp4);
        assert!(!c.audio_split && !c.save_cue && c.notify && c.hotkey.evdev);
        assert_eq!(c.profile.as_deref(), Some("turing"));
        assert_eq!(c.buffer_seconds, Some(30));
        assert_eq!(c.hotkey.save_clip, "Ctrl+Shift+S");
    }

    #[test]
    fn rejects_bad_mode() {
        assert!(Config::from_toml("[capture]\nmode = \"game\"\n").is_err());
    }

    #[test]
    fn load_rejects_values_out_of_range() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for (text, key) in [
            ("[encode]\nfps = 0\n", "encode.fps"),
            ("[encode]\nfps = 100000\n", "encode.fps"),
            (
                "[encode]\nkeyframe_interval_sec = 0\n",
                "keyframe_interval_sec",
            ),
            (
                "[encode]\nkeyframe_interval_sec = 4294967295\n",
                "keyframe_interval_sec",
            ),
            ("buffer_seconds = 0\n", "buffer_seconds"),
            ("[encode]\ncodec = \"vp9\"\n", "encode.codec"),
            ("[encode]\nrate_control = \"abr\"\n", "encode.rate_control"),
        ] {
            std::fs::write(&path, text).unwrap();
            match Config::load(&path) {
                Err(ConfigError::Invalid(_, e)) => assert!(e.contains(key), "{text}: {e}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        std::fs::write(
            &path,
            "buffer_seconds = 60\n[encode]\nfps = 240\nkeyframe_interval_sec = 1\ncodec = \"av1\"\n",
        )
        .unwrap();
        assert!(Config::load(&path).is_ok());
        assert_eq!(Config::default().validate(), Ok(()));
    }

    #[test]
    fn missing_file_gives_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let c = Config::load(&tmp.path().join("none.toml")).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn home_expands() {
        let c = Config::default();
        assert_eq!(
            c.save_dir_in(Some(Path::new("/home/u"))),
            PathBuf::from("/home/u/Videos/Revry")
        );
        assert_eq!(c.save_dir_in(None), PathBuf::from("~/Videos/Revry"));
    }

    fn full_config() -> Config {
        Config {
            save_dir: PathBuf::from("/data/clips"),
            capture: CaptureMode::Allowlist {
                apps: vec!["cs2".into()],
            },
            container: ContainerKind::Mp4,
            audio_split: false,
            hotkey: HotkeyConfig {
                save_clip: "Ctrl+Shift+S".into(),
                evdev: true,
            },
            save_cue: false,
            notify: true,
            profile: Some("turing".into()),
            buffer_seconds: Some(45),
            encode: EncodeOverrides {
                codec: Some("hevc".into()),
                rate_control: Some("vbr".into()),
                quality: Some(23),
                bitrate_kbps: Some(30_000),
                preset: Some("p4".into()),
                b_frames: Some(1),
                keyframe_interval_sec: Some(1),
                fps: Some(30),
            },
        }
    }

    #[test]
    fn save_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("new").join("config.toml");
        for c in [Config::default(), full_config()] {
            c.save(&path).unwrap();
            assert_eq!(Config::load(&path).unwrap(), c);
        }
        // The same file saved again with other values.
        let c = Config::default();
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), c);
    }

    #[test]
    fn empty_encode_table_is_not_written() {
        let text = toml::to_string(&Config::default()).unwrap();
        assert!(!text.contains("encode"), "{text}");
    }

    #[test]
    fn known_keys_cover_everything_that_is_written() {
        let all = [
            full_config(),
            Config {
                capture: CaptureMode::Manual,
                ..full_config()
            },
            Config {
                capture: CaptureMode::default(),
                ..full_config()
            },
        ];
        for c in all {
            let doc: DocumentMut = toml::to_string(&c).unwrap().parse().unwrap();
            fn check(t: &Table, name: &str) {
                for (k, v) in t {
                    assert!(known_keys(name).contains(&k), "{name}.{k}");
                    if let Item::Table(n) = v {
                        let child = if name.is_empty() {
                            k.to_string()
                        } else {
                            format!("{name}.{k}")
                        };
                        check(n, &child);
                    }
                }
            }
            check(doc.as_table(), "");
        }
    }

    #[test]
    fn save_keeps_comments_and_unknown_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "# my clips\nsave_dir = '/old'   # keep this\nfuture_key = 7\nnotify = true\n\n\
             [hotkey]\n# the key\nsave_clip = \"Alt+F10\"\nextra = 1\n",
        )
        .unwrap();
        let mut c = Config::load(&path).unwrap();
        c.save_dir = PathBuf::from("/new");
        c.hotkey.save_clip = "Alt+F9".into();
        c.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my clips"), "{text}");
        assert!(text.contains("# keep this"), "{text}");
        assert!(text.contains("# the key"), "{text}");
        assert!(text.contains("future_key = 7"), "{text}");
        assert!(text.contains("extra = 1"), "{text}");
        assert!(text.contains("save_dir = \"/new\"   # keep this"), "{text}");
        assert_eq!(Config::load(&path).unwrap(), c);
    }

    #[test]
    fn save_removes_keys_that_are_not_set() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let mut c = full_config();
        c.save(&path).unwrap();
        // Allowlist to desktop: `apps` goes, `monitor` comes.
        c.capture = CaptureMode::default();
        c.profile = None;
        c.buffer_seconds = None;
        c.encode.fps = None;
        c.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for gone in ["apps", "profile", "buffer_seconds", "fps"] {
            assert!(!text.contains(gone), "{gone} in {text}");
        }
        assert!(text.contains("monitor"), "{text}");
        assert_eq!(Config::load(&path).unwrap(), c);
        // All overrides cleared: the table goes.
        c.encode = EncodeOverrides::default();
        c.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("encode"), "{text}");
        assert_eq!(Config::load(&path).unwrap(), c);
    }

    #[test]
    fn save_keeps_unknown_keys_of_an_encode_table() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[encode]\nfps = 30\nmystery = 1\n").unwrap();
        Config::default().save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("mystery = 1") && !text.contains("fps"),
            "{text}"
        );
    }

    #[test]
    fn save_does_not_overwrite_a_bad_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "save_dir = [oops\n").unwrap();
        let err = Config::default().save(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Edit(..)), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "save_dir = [oops\n"
        );
    }

    #[test]
    fn overrides_apply_over_the_profile() {
        let mut rec = crate::ProfileSet::builtin()
            .resolve(crate::Vendor::Nvidia, "ada", None)
            .unwrap()
            .recommended
            .clone();
        assert!(EncodeOverrides::default().is_empty());
        let before = rec.clone();
        EncodeOverrides::default().apply(&mut rec);
        assert_eq!(rec, before);
        let o = EncodeOverrides {
            quality: Some(18),
            fps: Some(30),
            ..EncodeOverrides::default()
        };
        assert!(!o.is_empty());
        o.apply(&mut rec);
        assert_eq!(
            (rec.cqp_value, rec.fps, rec.target_quality),
            (Some(18), 30, None)
        );
        let o = EncodeOverrides {
            rate_control: Some("vbr".into()),
            quality: Some(20),
            bitrate_kbps: Some(40_000),
            ..EncodeOverrides::default()
        };
        o.apply(&mut rec);
        assert_eq!(rec.target_quality, Some(20));
        assert_eq!(rec.average_bitrate, Some(40_000));
        assert_eq!(rec.cqp_value, Some(18));
    }

    #[test]
    fn clip_name_format() {
        let t = jiff::civil::date(2026, 3, 7).at(9, 5, 2, 0);
        assert_eq!(
            clip_file_name(&t, ContainerKind::Mkv),
            "Revry_2026-03-07_09-05-02.mkv"
        );
        assert_eq!(
            clip_file_name(&t, ContainerKind::Mp4),
            "Revry_2026-03-07_09-05-02.mp4"
        );
    }

    #[test]
    fn clip_path_avoids_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let a = reserve_clip_path(tmp.path(), ContainerKind::Mkv).unwrap();
        let b = reserve_clip_path(tmp.path(), ContainerKind::Mkv).unwrap();
        assert_ne!(a, b);
        assert!(a.exists() && b.exists());
        assert!(b.extension().is_some_and(|e| e == "mkv"));
    }

    #[test]
    fn clip_path_is_unique_across_threads() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let paths: Vec<PathBuf> = (0..8)
            .map(|_| {
                let d = dir.clone();
                std::thread::spawn(move || reserve_clip_path(&d, ContainerKind::Mp4).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len());
    }

    #[test]
    fn concurrent_saves_do_not_collide() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    for j in 0..5 {
                        let cfg = Config {
                            buffer_seconds: Some(30 + i + j),
                            ..Config::default()
                        };
                        cfg.save(&p).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let loaded = Config::load(&path).unwrap();
        assert!(loaded.buffer_seconds.is_some());
        let entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec!["config.toml"]);
    }
}
