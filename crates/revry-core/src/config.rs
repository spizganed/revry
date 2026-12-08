//! User config: `$XDG_CONFIG_HOME/revry/config.toml`.
//!
//! A missing file gives the defaults. A missing key gives its default.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the daemon captures, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum CaptureMode {
    /// Buffer one monitor all the time.
    Desktop {
        /// `active`, or a monitor number from 1.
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
        }
    }
}

/// Config load error.
#[derive(Debug)]
pub enum ConfigError {
    Io(PathBuf, std::io::Error),
    Parse(PathBuf, toml::de::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "cannot read {}: {e}", p.display()),
            Self::Parse(p, e) => write!(f, "cannot parse {}: {e}", p.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Parse TOML text.
    pub fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// Load `path`. A missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text).map_err(|e| ConfigError::Parse(path.into(), e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Io(path.into(), e)),
        }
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
}
