//! GPU prober: PCI IDs from `/sys/class/drm`, and the profile pick.
//!
//! The prober reads `card*/device/vendor` and `card*/device/device`.
//! The live encoder probe lives in `revry-encode` (it opens real encoders
//! through FFmpeg). Its result, [`EncoderCaps`], comes in here as plain data.

use std::path::Path;

use crate::profile::{GpuProfile, ProfileSet, Vendor};

/// One GPU from sysfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciGpu {
    pub vendor_id: u16,
    pub device_id: u16,
    /// Dedicated VRAM in bytes, from `device/mem_info_vram_total`. Only the
    /// `amdgpu` driver writes this file; it is `None` for other drivers.
    pub vram_bytes: Option<u64>,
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
            let vram_bytes = std::fs::read_to_string(path.join("device/mem_info_vram_total"))
                .ok()
                .and_then(|t| t.trim().parse().ok());
            let gpu = PciGpu {
                vendor_id,
                device_id,
                vram_bytes,
            };
            if !out.contains(&gpu) {
                out.push(gpu);
            }
        }
    }
    out
}

/// What the GPU encoders can do, from the live probe in `revry-encode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderCaps {
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
    /// Most B-frames the HEVC encoder (H.264 without HEVC) accepts, up to
    /// the most that any profile asks for. `u32::MAX` when not probed
    /// (VA-API).
    pub max_bframes: u32,
}

impl EncoderCaps {
    /// Generation that these caps show, or `None` when they do not tell
    /// (the caller then uses the vendor baseline).
    ///
    /// - NVIDIA: AV1 encode is Ada or newer. Else HEVC with B-frames is
    ///   Turing or newer (Ampere has the same encoder as Turing, so only a
    ///   PCI override or the config picks `ampere`). HEVC without B-frames
    ///   is the `volta_tu117` encoder (also Pascal).
    /// - AMD: AV1 encode is VCN4 or newer, `rdna3`.
    /// - Intel: no caps change the profile.
    pub fn generation(&self, vendor: Vendor) -> Option<&'static str> {
        match vendor {
            Vendor::Nvidia if self.av1 => Some("ada"),
            Vendor::Nvidia if self.hevc && self.max_bframes == 0 => Some("volta_tu117"),
            Vendor::Nvidia if self.hevc => Some("turing"),
            Vendor::Amd if self.av1 => Some("rdna3"),
            _ => None,
        }
    }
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

/// The GPU that encodes: the discrete GPU on a hybrid system.
///
/// Only GPUs of a known vendor count. Order: NVIDIA first (NVIDIA has no
/// integrated GPU on PC), then the most dedicated VRAM (an integrated AMD
/// GPU reports a small value), then the lowest card number. An Intel GPU
/// has no VRAM value, so it ranks last unless it is the only GPU.
pub fn pick_gpu(gpus: &[PciGpu]) -> Option<&PciGpu> {
    gpus.iter()
        .filter(|g| g.vendor().is_some())
        .min_by_key(|g| {
            (
                g.vendor() != Some(Vendor::Nvidia),
                std::cmp::Reverse(g.vram_bytes.unwrap_or(0)),
            )
        })
}

/// Pick a profile.
///
/// 1. `forced` (the config `profile` key) names a generation: it wins.
/// 2. Else the GPU from [`pick_gpu`]: its PCI override, else the generation
///    that the live `caps` show, else the vendor baseline generation.
pub fn resolve_profile<'a>(
    set: &'a ProfileSet,
    gpus: &[PciGpu],
    forced: Option<&str>,
    caps: Option<&EncoderCaps>,
) -> Option<&'a GpuProfile> {
    if let Some(generation) = forced {
        return set
            .profiles()
            .iter()
            .find(|p| p.architecture.generation.eq_ignore_ascii_case(generation));
    }
    let gpu = pick_gpu(gpus)?;
    let vendor = gpu.vendor()?;
    let pci = gpu.pci_id();
    caps.and_then(|c| c.generation(vendor))
        .and_then(|g| set.resolve(vendor, g, Some(&pci)))
        .or_else(|| set.resolve(vendor, baseline_generation(vendor), Some(&pci)))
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
            vram_bytes: None,
        };
        let p = resolve_profile(&set, &[tu117], None, None).unwrap();
        assert_eq!(p.architecture.generation, "volta_tu117");
        let unknown_nv = PciGpu {
            vendor_id: 0x10de,
            device_id: 0xffff,
            vram_bytes: None,
        };
        let p = resolve_profile(&set, &[unknown_nv], None, None).unwrap();
        assert_eq!(p.architecture.generation, "turing");
        let p = resolve_profile(&set, &[unknown_nv], Some("ada"), None).unwrap();
        assert_eq!(p.architecture.generation, "ada");
        let arm = PciGpu {
            vendor_id: 0x13b5,
            device_id: 1,
            vram_bytes: None,
        };
        assert!(resolve_profile(&set, &[arm], None, None).is_none());
    }

    fn caps(h264: bool, hevc: bool, av1: bool, max_bframes: u32) -> EncoderCaps {
        EncoderCaps {
            h264,
            hevc,
            av1,
            max_bframes,
        }
    }

    #[test]
    fn caps_map_to_generations() {
        use Vendor::*;
        assert_eq!(caps(true, true, true, 2).generation(Nvidia), Some("ada"));
        assert_eq!(
            caps(true, true, false, 2).generation(Nvidia),
            Some("turing")
        );
        assert_eq!(
            caps(true, true, false, 1).generation(Nvidia),
            Some("turing")
        );
        assert_eq!(
            caps(true, true, false, 0).generation(Nvidia),
            Some("volta_tu117")
        );
        assert_eq!(caps(true, false, false, 0).generation(Nvidia), None);
        assert_eq!(
            caps(true, true, true, u32::MAX).generation(Amd),
            Some("rdna3")
        );
        assert_eq!(caps(true, true, false, u32::MAX).generation(Amd), None);
        assert_eq!(caps(true, true, true, u32::MAX).generation(Intel), None);
    }

    #[test]
    fn caps_pick_the_profile() {
        let set = ProfileSet::builtin();
        let unknown_nv = gpu(0x10de, 0xffff, None);
        let pick = |c: EncoderCaps| {
            resolve_profile(&set, &[unknown_nv], None, Some(&c))
                .unwrap()
                .architecture
                .generation
                .clone()
        };
        assert_eq!(pick(caps(true, true, true, 2)), "ada");
        assert_eq!(pick(caps(true, true, false, 0)), "volta_tu117");
        // No signal: the baseline.
        assert_eq!(pick(caps(true, false, false, 0)), "turing");
        // A PCI override still wins over the caps.
        let tu117 = gpu(0x10de, 0x1f82, None);
        let p = resolve_profile(&set, &[tu117], None, Some(&caps(true, true, true, 2))).unwrap();
        assert_eq!(p.architecture.generation, "volta_tu117");
        // The config wins over the caps.
        let p = resolve_profile(
            &set,
            &[unknown_nv],
            Some("turing"),
            Some(&caps(true, true, true, 2)),
        )
        .unwrap();
        assert_eq!(p.architecture.generation, "turing");
    }

    fn gpu(vendor_id: u16, device_id: u16, vram_bytes: Option<u64>) -> PciGpu {
        PciGpu {
            vendor_id,
            device_id,
            vram_bytes,
        }
    }

    #[test]
    fn hybrid_picks_the_discrete_gpu() {
        let set = ProfileSet::builtin();
        // Ryzen iGPU on card0, RTX 2060 on card1.
        let igpu = gpu(0x1002, 0x1638, Some(512 << 20));
        let rtx = gpu(0x10de, 0x1f08, None);
        assert_eq!(pick_gpu(&[igpu, rtx]), Some(&rtx));
        assert_eq!(pick_gpu(&[rtx, igpu]), Some(&rtx));
        let p = resolve_profile(&set, &[igpu, rtx], None, None).unwrap();
        assert_eq!(p.architecture.vendor, Vendor::Nvidia);
        // Intel iGPU on card0, NVIDIA on card1.
        let intel = gpu(0x8086, 0x9a49, None);
        assert_eq!(pick_gpu(&[intel, rtx]), Some(&rtx));
        // AMD iGPU and AMD dGPU: the larger VRAM wins.
        let rx = gpu(0x1002, 0x73bf, Some(16 << 30));
        assert_eq!(pick_gpu(&[igpu, rx]), Some(&rx));
        // Unknown vendors are skipped.
        let arm = gpu(0x13b5, 1, None);
        assert_eq!(pick_gpu(&[arm, intel]), Some(&intel));
        assert_eq!(pick_gpu(&[arm]), None);
        // Equal rank: the first card stays.
        let a = gpu(0x8086, 1, None);
        let b = gpu(0x8086, 2, None);
        assert_eq!(pick_gpu(&[a, b]), Some(&a));
    }

    #[test]
    fn reads_vram_from_sysfs() {
        let tmp = tempfile::tempdir().unwrap();
        card(tmp.path(), "card0", "0x1002\n", "0x1638\n");
        std::fs::write(
            tmp.path().join("card0/device/mem_info_vram_total"),
            "536870912\n",
        )
        .unwrap();
        card(tmp.path(), "card1", "0x10de\n", "0x1f08\n");
        let gpus = probe_drm(tmp.path());
        assert_eq!(gpus[0].vram_bytes, Some(536_870_912));
        assert_eq!(gpus[1].vram_bytes, None);
        assert_eq!(pick_gpu(&gpus), Some(&gpus[1]));
    }
}
