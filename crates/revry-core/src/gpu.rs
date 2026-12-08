//! GPU prober: PCI IDs from `/sys/class/drm`, and the profile pick.
//!
//! The prober reads `card*/device/vendor` and `card*/device/device`.
//! Live encoder probing (NVENC caps, VA-API config attributes) is a later
//! step; see the TODO in [`resolve_profile`].

use std::path::Path;

use crate::profile::{GpuProfile, ProfileSet, Vendor};

/// One GPU from sysfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciGpu {
    pub vendor_id: u16,
    pub device_id: u16,
}

impl PciGpu {
    /// The vendor, if Revry knows it.
    pub fn vendor(&self) -> Option<Vendor> {
        vendor_from_pci(self.vendor_id)
    }

    /// `vendor:device` in lower case hex, the format of `pci_id_overrides`.
    pub fn pci_id(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor_id, self.device_id)
    }
}

/// Map a PCI vendor ID to a vendor.
pub fn vendor_from_pci(id: u16) -> Option<Vendor> {
    match id {
        0x10de => Some(Vendor::Nvidia),
        0x1002 => Some(Vendor::Amd),
        0x8086 => Some(Vendor::Intel),
        _ => None,
    }
}

/// Parse a sysfs hex value such as `0x10de\n`.
fn parse_hex(text: &str) -> Option<u16> {
    let t = text.trim();
    u16::from_str_radix(t.strip_prefix("0x").unwrap_or(t), 16).ok()
}

/// Read the GPUs under `drm_root` (normally `/sys/class/drm`). Only
/// `card<N>` entries count; connectors (`card0-DP-1`) do not. The list is
/// sorted by card name and has no duplicates.
pub fn probe_drm(drm_root: &Path) -> Vec<PciGpu> {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return Vec::new();
    };
    let mut cards: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let n = name.strip_prefix("card")?;
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some((name, e.path()))
        })
        .collect();
    cards.sort();
    let mut out = Vec::new();
    for (_, path) in cards {
        let read = |f: &str| {
            std::fs::read_to_string(path.join("device").join(f))
                .ok()
                .and_then(|t| parse_hex(&t))
        };
        if let (Some(vendor_id), Some(device_id)) = (read("vendor"), read("device")) {
            let gpu = PciGpu {
                vendor_id,
                device_id,
            };
            if !out.contains(&gpu) {
                out.push(gpu);
            }
        }
    }
    out
}

/// Generation to try when no PCI override matches and no live probe ran.
/// These are the reference baselines of each vendor.
fn baseline_generation(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Nvidia => "turing",
        Vendor::Amd => "rdna2",
        Vendor::Intel => "qsv",
    }
}

/// Pick a profile.
///
/// 1. `forced` (the config `profile` key) names a generation: it wins.
/// 2. Else the first GPU of a known vendor: its PCI override, else the
///    vendor baseline generation.
pub fn resolve_profile<'a>(
    set: &'a ProfileSet,
    gpus: &[PciGpu],
    forced: Option<&str>,
) -> Option<&'a GpuProfile> {
    if let Some(generation) = forced {
        return set
            .profiles()
            .iter()
            .find(|p| p.architecture.generation.eq_ignore_ascii_case(generation));
    }
    let gpu = gpus.iter().find(|g| g.vendor().is_some())?;
    let vendor = gpu.vendor()?;
    // TODO(M3+): live capability probe goes here. Query NVENC caps
    // (NV_ENC_CAPS_NUM_MAX_BFRAMES, codec support) or VA-API config
    // attributes, map them to a generation, and pass `max_bframes` to
    // `revry_encode::candidates`.
    set.resolve(vendor, baseline_generation(vendor), Some(&gpu.pci_id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(root: &Path, name: &str, vendor: &str, device: &str) {
        let d = root.join(name).join("device");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("vendor"), vendor).unwrap();
        std::fs::write(d.join("device"), device).unwrap();
    }

    #[test]
    fn reads_cards_and_skips_connectors() {
        let tmp = tempfile::tempdir().unwrap();
        card(tmp.path(), "card1", "0x10de\n", "0x1f08\n");
        card(tmp.path(), "card0", "0x8086\n", "0x9a49\n");
        card(tmp.path(), "card1-DP-1", "0x1002\n", "0x73bf\n");
        std::fs::create_dir_all(tmp.path().join("renderD128")).unwrap();
        let gpus = probe_drm(tmp.path());
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].vendor(), Some(Vendor::Intel));
        assert_eq!(gpus[1].pci_id(), "10de:1f08");
    }

    #[test]
    fn missing_root_is_empty() {
        assert!(probe_drm(Path::new("/nonexistent/drm")).is_empty());
    }

    #[test]
    fn resolves_override_baseline_and_forced() {
        let set = ProfileSet::builtin();
        let tu117 = PciGpu {
            vendor_id: 0x10de,
            device_id: 0x1f82,
        };
        let p = resolve_profile(&set, &[tu117], None).unwrap();
        assert_eq!(p.architecture.generation, "volta_tu117");
        let unknown_nv = PciGpu {
            vendor_id: 0x10de,
            device_id: 0xffff,
        };
        let p = resolve_profile(&set, &[unknown_nv], None).unwrap();
        assert_eq!(p.architecture.generation, "turing");
        let p = resolve_profile(&set, &[unknown_nv], Some("ada")).unwrap();
        assert_eq!(p.architecture.generation, "ada");
        let arm = PciGpu {
            vendor_id: 0x13b5,
            device_id: 1,
        };
        assert!(resolve_profile(&set, &[arm], None).is_none());
    }
}
