//! GPU profile types, loader and resolver.
//!
//! The resolver matches on vendor and generation. PCI IDs only override
//! the match for known cards and quirks (for example TU117).

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// GPU vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
}

/// The `[architecture]` table of a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Architecture {
    pub vendor: Vendor,
    pub generation: String,
    #[serde(default)]
    pub min_release_year: Option<u32>,
    /// PCI IDs as `vendor:device`, lower case hex. Overrides and quirks only.
    #[serde(default)]
    pub pci_id_overrides: Vec<String>,
}

/// The `[recommended]` table of a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recommended {
    pub codec: String,
    pub rate_control: String,
    #[serde(default)]
    pub cqp_value: Option<u32>,
    #[serde(default)]
    pub target_quality: Option<u32>,
    #[serde(default)]
    pub average_bitrate: Option<u32>,
    #[serde(default)]
    pub nvenc_preset: Option<String>,
    #[serde(default)]
    pub two_pass: Option<String>,
    #[serde(default)]
    pub spatial_aq: Option<bool>,
    #[serde(default)]
    pub temporal_aq: Option<bool>,
    pub b_frames: u32,
    pub keyframe_interval_sec: u32,
    pub max_resolution: String,
    pub fps: u32,
    pub buffer_seconds: u32,
    /// Replay buffer storage target. Only `"ram"` is supported; `"disk"` is
    /// not implemented yet.
    pub buffer_storage: String,
}

impl Recommended {
    /// Maximum `(width, height)` parsed from `max_resolution`.
    pub fn max_resolution_bounds(&self) -> Option<(u32, u32)> {
        parse_max_resolution(&self.max_resolution)
    }
}

/// Parses a resolution cap label (such as `"1080p"`, `"1440p"`, `"4k"`,
/// `"2160p"`) into a 16:9 `(width, height)` bounding box.
pub fn parse_max_resolution(spec: &str) -> Option<(u32, u32)> {
    let s = spec.trim().to_ascii_lowercase();
    match s.as_str() {
        "720p" => Some((1280, 720)),
        "1080p" => Some((1920, 1080)),
        "1440p" => Some((2560, 1440)),
        "4k" | "2160p" => Some((3840, 2160)),
        _ => {
            let h = s.strip_suffix('p')?.parse::<u32>().ok()?;
            if h < 2 {
                return None;
            }
            let h = h & !1;
            let w = ((u64::from(h) * 16) / 9) as u32 & !1;
            Some((w.max(2), h))
        }
    }
}

/// Caps `(width, height)` to fit inside `(max_w, max_h)`, keeping aspect
/// ratio and even output dimensions. Never upscales. Swaps the bounds for
/// portrait inputs so the long edge matches `max_w`.
pub fn cap_resolution(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_w < 2 || max_h < 2 {
        return (width, height);
    }
    let (lim_w, lim_h) = if height > width {
        (max_h, max_w)
    } else {
        (max_w, max_h)
    };
    if width <= lim_w && height <= lim_h {
        return (width, height);
    }
    let scale = (f64::from(lim_w) / f64::from(width)).min(f64::from(lim_h) / f64::from(height));
    let out_w = ((f64::from(width) * scale).round() as u32).min(lim_w);
    let out_h = ((f64::from(height) * scale).round() as u32).min(lim_h);
    ((out_w & !1).max(2), (out_h & !1).max(2))
}

/// One GPU profile file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuProfile {
    pub architecture: Architecture,
    pub recommended: Recommended,
}

/// Profile loading error.
#[derive(Debug)]
pub enum ProfileError {
    Io(PathBuf, std::io::Error),
    Parse(PathBuf, toml::de::Error),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "cannot read {}: {e}", p.display()),
            Self::Parse(p, e) => write!(f, "cannot parse {}: {e}", p.display()),
        }
    }
}

impl std::error::Error for ProfileError {}

impl GpuProfile {
    /// Parse a profile from TOML text.
    pub fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }
}

macro_rules! builtin {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../../../profiles/gpus/", $name)))),*]
    };
}

/// The files of `profiles/gpus`, sorted by name.
const BUILTIN: &[(&str, &str)] = builtin!(
    "amd_rdna1.toml",
    "amd_rdna2.toml",
    "amd_rdna3.toml",
    "amd_rdna4.toml",
    "intel_qsv.toml",
    "nvidia_ada.toml",
    "nvidia_ampere.toml",
    "nvidia_turing.toml",
    "nvidia_volta_tu117.toml",
);

/// A set of loaded profiles.
#[derive(Debug, Clone, Default)]
pub struct ProfileSet {
    profiles: Vec<GpuProfile>,
}

impl ProfileSet {
    pub fn new(profiles: Vec<GpuProfile>) -> Self {
        Self { profiles }
    }

    /// Load every `*.toml` file in `dir`, sorted by file name.
    pub fn load_dir(dir: &Path) -> Result<Self, ProfileError> {
        let io = |e| ProfileError::Io(dir.to_path_buf(), e);
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            if path.extension().is_some_and(|e| e == "toml") {
                paths.push(path);
            }
        }
        paths.sort();
        let mut profiles = Vec::with_capacity(paths.len());
        for path in paths {
            let text = fs::read_to_string(&path).map_err(|e| ProfileError::Io(path.clone(), e))?;
            let profile =
                GpuProfile::from_toml(&text).map_err(|e| ProfileError::Parse(path.clone(), e))?;
            profiles.push(profile);
        }
        Ok(Self { profiles })
    }

    /// The profiles in `profiles/gpus`, built into the binary.
    pub fn builtin() -> Self {
        let profiles = BUILTIN
            .iter()
            .map(|(name, text)| {
                GpuProfile::from_toml(text)
                    .unwrap_or_else(|e| panic!("built-in profile {name}: {e}"))
            })
            .collect();
        Self { profiles }
    }

    pub fn profiles(&self) -> &[GpuProfile] {
        &self.profiles
    }

    /// Pick a profile. A PCI ID override wins. Else match vendor and generation.
    pub fn resolve(
        &self,
        vendor: Vendor,
        generation: &str,
        pci_id: Option<&str>,
    ) -> Option<&GpuProfile> {
        if let Some(id) = pci_id
            && let Some(p) = self.profiles.iter().find(|p| {
                p.architecture.vendor == vendor
                    && p.architecture
                        .pci_id_overrides
                        .iter()
                        .any(|o| o.eq_ignore_ascii_case(id))
            })
        {
            return Some(p);
        }
        self.profiles.iter().find(|p| {
            p.architecture.vendor == vendor
                && p.architecture.generation.eq_ignore_ascii_case(generation)
        })
    }
}

/// B-frame count to use: the profile value, clamped to the live encoder limit.
///
/// `max_bframes` comes from `NV_ENC_CAPS_NUM_MAX_BFRAMES` on NVIDIA.
pub fn effective_b_frames(profile: &GpuProfile, max_bframes: u32) -> u32 {
    profile.recommended.b_frames.min(max_bframes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load() -> ProfileSet {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/gpus");
        ProfileSet::load_dir(&dir).expect("profiles load")
    }

    #[test]
    fn all_profiles_parse() {
        let set = load();
        assert_eq!(set.profiles().len(), 9);
    }

    #[test]
    fn builtin_matches_dir() {
        assert_eq!(ProfileSet::builtin().profiles(), load().profiles());
    }

    #[test]
    fn resolves_turing_by_generation() {
        let set = load();
        let p = set.resolve(Vendor::Nvidia, "turing", None).unwrap();
        assert_eq!(p.architecture.generation, "turing");
    }

    #[test]
    fn pci_override_picks_turing() {
        let set = load();
        let p = set
            .resolve(Vendor::Nvidia, "unknown", Some("10de:1f08"))
            .unwrap();
        assert_eq!(p.architecture.generation, "turing");
    }

    #[test]
    fn pci_override_beats_generation() {
        let set = load();
        let id = "10DE:1F82";
        let p = set.resolve(Vendor::Nvidia, "turing", Some(id)).unwrap();
        assert_eq!(p.architecture.generation, "volta_tu117");
    }

    #[test]
    fn tu117_has_no_b_frames() {
        let set = load();
        let p = set.resolve(Vendor::Nvidia, "volta_tu117", None).unwrap();
        assert_eq!(p.recommended.b_frames, 0);
    }

    #[test]
    fn pci_ids_are_unique() {
        let set = load();
        let mut seen = std::collections::HashSet::new();
        for p in set.profiles() {
            for id in &p.architecture.pci_id_overrides {
                assert!(seen.insert(id.to_lowercase()), "duplicate {id}");
            }
        }
    }

    #[test]
    fn clamp_works() {
        let set = load();
        let turing = set.resolve(Vendor::Nvidia, "turing", None).unwrap();
        assert_eq!(effective_b_frames(turing, 0), 0);
        assert_eq!(effective_b_frames(turing, 1), 1);
        assert_eq!(effective_b_frames(turing, 4), 2);
    }

    #[test]
    fn parses_max_resolution_labels() {
        assert_eq!(parse_max_resolution("720p"), Some((1280, 720)));
        assert_eq!(parse_max_resolution("1080p"), Some((1920, 1080)));
        assert_eq!(parse_max_resolution("1440p"), Some((2560, 1440)));
        assert_eq!(parse_max_resolution("4k"), Some((3840, 2160)));
        assert_eq!(parse_max_resolution("4K"), Some((3840, 2160)));
        assert_eq!(parse_max_resolution("2160p"), Some((3840, 2160)));
        assert_eq!(parse_max_resolution("900p"), Some((1600, 900)));
        assert_eq!(parse_max_resolution(""), None);
        assert_eq!(parse_max_resolution("bogus"), None);
    }

    #[test]
    fn caps_resolution_preserving_aspect_and_even_dims() {
        // 4K -> 1440p and 1080p.
        assert_eq!(cap_resolution(3840, 2160, 2560, 1440), (2560, 1440));
        assert_eq!(cap_resolution(3840, 2160, 1920, 1080), (1920, 1080));
        // 1440p -> 1080p.
        assert_eq!(cap_resolution(2560, 1440, 1920, 1080), (1920, 1080));
        // Never upscales when already within the cap.
        assert_eq!(cap_resolution(1920, 1080, 2560, 1440), (1920, 1080));
        assert_eq!(cap_resolution(1280, 720, 1920, 1080), (1280, 720));
        // 16:10 and 21:9 keep aspect and produce even dimensions.
        assert_eq!(cap_resolution(3840, 2400, 2560, 1440), (2304, 1440));
        let (w, h) = cap_resolution(3440, 1440, 1920, 1080);
        assert_eq!((w, h), (1920, 804));
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        // Portrait 4K caps to 1080x1920.
        assert_eq!(cap_resolution(2160, 3840, 1920, 1080), (1080, 1920));
        // Odd input scales to even output.
        let (w, h) = cap_resolution(3840, 1081, 1920, 1080);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(w <= 1920 && h <= 1080);
        // Zero guard.
        assert_eq!(cap_resolution(0, 0, 1920, 1080), (0, 0));
    }

    #[test]
    fn all_profiles_have_valid_max_resolution() {
        for p in load().profiles() {
            assert!(
                p.recommended.max_resolution_bounds().is_some(),
                "invalid max_resolution in {}",
                p.architecture.generation
            );
        }
    }
}
