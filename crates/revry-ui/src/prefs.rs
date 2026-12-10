//! UI preferences: `$XDG_CONFIG_HOME/revry/ui.toml`, next to `config.toml`.
//!
//! The daemon does not read this file. A missing file or key gives the
//! default. A bad file gives the defaults and one log line.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::library::SortKey;
use crate::tokens::{ThemeName, TypePreset};
use crate::update::UpdateMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub theme: ThemeName,
    #[serde(rename = "type")]
    pub preset: TypePreset,
    pub sidebar_collapsed: bool,
    /// Order of the clip list.
    pub sort: SortKey,
    /// What the app does about new releases.
    pub updates: UpdateMode,
    /// Unix seconds of the last update check. 0 when never.
    pub last_update_check: u64,
}

/// Path of `ui.toml`.
pub fn path() -> PathBuf {
    revry_core::config::config_path().with_file_name("ui.toml")
}

impl Prefs {
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|err| {
                log::warn!("ignoring {}: {err}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Write the file. The write goes to a temporary file first, so a crash
    /// does not leave half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = toml::to_string(self).map_err(std::io::Error::other)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revry/ui.toml");
        assert_eq!(Prefs::load(&path), Prefs::default());
        let prefs = Prefs {
            theme: ThemeName::DaylightPaper,
            preset: TypePreset::B,
            sidebar_collapsed: true,
            sort: SortKey::Size,
            updates: UpdateMode::Auto,
            last_update_check: 1_700_000_000,
        };
        prefs.save(&path).unwrap();
        assert_eq!(Prefs::load(&path), prefs);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("theme = \"daylight-paper\""), "{text}");
        assert!(text.contains("sort = \"size\""), "{text}");
        assert!(text.contains("updates = \"auto\""), "{text}");
        std::fs::write(&path, "theme = 5").unwrap();
        assert_eq!(Prefs::load(&path), Prefs::default());
    }
}
