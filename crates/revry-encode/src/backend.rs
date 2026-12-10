//! Encoder backend selection and option mapping.
//!
//! The functions in this module are pure. They turn a GPU profile into an
//! ordered list of encoder candidates with FFmpeg option sets. No encoder
//! opens here; `Encoder::open` tries the candidates in order.

use revry_core::{GpuProfile, Recommended, Vendor, effective_b_frames};

use crate::EncodeError;

/// Video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    /// Parse the `codec` field of a profile.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "h264" => Some(Self::H264),
            "hevc" | "h265" => Some(Self::Hevc),
            "av1" => Some(Self::Av1),
            _ => None,
        }
    }
}

/// Encoder backend family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    Nvenc,
    Vaapi,
    /// libx264 / libx265. For tests and development only.
    Software,
}

/// Which backend family the caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendPreference {
    /// The hardware backend for the profile vendor. Never software.
    #[default]
    Auto,
    /// Software encoders only. Only when the user config asks for it.
    Software,
}

/// Rate control mode of a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    Cqp,
    Vbr,
    Cbr,
}

impl RateControl {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "cqp" => Some(Self::Cqp),
            "vbr" => Some(Self::Vbr),
            "cbr" => Some(Self::Cbr),
            _ => None,
        }
    }
}

/// FFmpeg encoder options as `(key, value)` pairs, in order.
pub type EncoderOptions = Vec<(&'static str, String)>;

/// One encoder to try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// FFmpeg encoder name, for example `hevc_nvenc`.
    pub encoder: &'static str,
    pub backend: Backend,
    pub codec: Codec,
    pub vendor: Vendor,
    /// Option sets to try in order. The first set that opens wins.
    pub option_sets: Vec<EncoderOptions>,
}

/// Default QP when the profile has no `cqp_value`.
const DEFAULT_QP: u32 = 23;

/// FFmpeg encoder name for a backend and codec.
pub fn encoder_name(backend: Backend, codec: Codec) -> Option<&'static str> {
    match (backend, codec) {
        (Backend::Nvenc, Codec::H264) => Some("h264_nvenc"),
        (Backend::Nvenc, Codec::Hevc) => Some("hevc_nvenc"),
        (Backend::Nvenc, Codec::Av1) => Some("av1_nvenc"),
        (Backend::Vaapi, Codec::H264) => Some("h264_vaapi"),
        (Backend::Vaapi, Codec::Hevc) => Some("hevc_vaapi"),
        (Backend::Vaapi, Codec::Av1) => Some("av1_vaapi"),
        (Backend::Software, Codec::H264) => Some("libx264"),
        (Backend::Software, Codec::Hevc) => Some("libx265"),
        (Backend::Software, Codec::Av1) => None,
    }
}

/// Codec order: the profile codec first, then HEVC, then H.264.
///
/// AV1 is never a fallback. A card that cannot open HEVC cannot open AV1.
pub fn codec_order(preferred: Codec) -> Vec<Codec> {
    let mut out = vec![preferred];
    for c in [Codec::Hevc, Codec::H264] {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// GOP length in frames: `fps * keyframe_interval_sec`, at least 1. A
/// product above `u32::MAX` stays at `u32::MAX`.
pub fn gop_frames(rec: &Recommended) -> u32 {
    rec.fps.saturating_mul(rec.keyframe_interval_sec).max(1)
}

fn rate_control(rec: &Recommended) -> Result<RateControl, EncodeError> {
    RateControl::parse(&rec.rate_control)
        .ok_or_else(|| EncodeError::Profile(format!("unknown rate_control {}", rec.rate_control)))
}

/// Average bitrate option value. The profile value is in kbit/s.
fn bitrate(rec: &Recommended) -> Option<String> {
    rec.average_bitrate
        .filter(|&b| b > 0)
        .map(|b| format!("{b}k"))
}

fn flag(v: bool) -> String {
    if v { "1" } else { "0" }.to_string()
}

/// NVENC options for a profile.
///
/// `b_frames` is the clamped value from `effective_b_frames`.
pub fn nvenc_options(rec: &Recommended, b_frames: u32) -> Result<EncoderOptions, EncodeError> {
    let rc = rate_control(rec)?;
    let mut o: EncoderOptions = Vec::new();
    if let Some(p) = &rec.nvenc_preset {
        o.push(("preset", p.clone()));
    }
    match rc {
        RateControl::Cqp => {
            o.push(("rc", "constqp".into()));
            o.push(("qp", rec.cqp_value.unwrap_or(DEFAULT_QP).to_string()));
        }
        RateControl::Vbr | RateControl::Cbr => {
            o.push((
                "rc",
                if rc == RateControl::Vbr { "vbr" } else { "cbr" }.into(),
            ));
            if let Some(q) = rec.target_quality {
                o.push(("cq", q.to_string()));
            }
            // `b = 0` with VBR lets `cq` drive quality.
            o.push(("b", bitrate(rec).unwrap_or_else(|| "0".into())));
            // Constant QP disables multipass, so only VBR and CBR set it.
            let mp = match rec.two_pass.as_deref() {
                Some("quarter_res") => "qres",
                Some("full_res") => "fullres",
                _ => "disabled",
            };
            o.push(("multipass", mp.into()));
        }
    }
    if let Some(v) = rec.spatial_aq {
        o.push(("spatial-aq", flag(v)));
    }
    if let Some(v) = rec.temporal_aq {
        o.push(("temporal-aq", flag(v)));
    }
    o.push(("bf", b_frames.to_string()));
    o.push(("g", gop_frames(rec).to_string()));
    Ok(o)
}

/// VA-API rate control and quality options. Every set includes these.
fn vaapi_core(rec: &Recommended, codec: Codec) -> Result<EncoderOptions, EncodeError> {
    let rc = rate_control(rec)?;
    let mut o: EncoderOptions = Vec::new();
    match rc {
        RateControl::Cqp => {
            o.push(("rc_mode", "CQP".into()));
            let qp = rec.cqp_value.unwrap_or(DEFAULT_QP).to_string();
            // av1_vaapi has no private `qp` option. It reads `global_quality`.
            let key = if codec == Codec::Av1 {
                "global_quality"
            } else {
                "qp"
            };
            o.push((key, qp));
        }
        RateControl::Vbr | RateControl::Cbr => {
            o.push((
                "rc_mode",
                if rc == RateControl::Vbr { "VBR" } else { "CBR" }.into(),
            ));
            if let Some(b) = bitrate(rec) {
                o.push(("b", b));
            }
        }
    }
    o.push(("g", gop_frames(rec).to_string()));
    Ok(o)
}

/// VA-API option sets: the full set first, then a minimal set.
///
/// Some drivers reject controls (for example Mesa `radeonsi` on RDNA4).
/// The minimal set keeps only rate control, quality and GOP length.
pub fn vaapi_option_sets(
    rec: &Recommended,
    codec: Codec,
    b_frames: u32,
) -> Result<Vec<EncoderOptions>, EncodeError> {
    let minimal = vaapi_core(rec, codec)?;
    let mut full = minimal.clone();
    full.push(("bf", b_frames.to_string()));
    Ok(vec![full, minimal])
}

/// Software options (libx264 / libx265). Fast preset for development.
pub fn software_options(rec: &Recommended, b_frames: u32) -> Result<EncoderOptions, EncodeError> {
    let rc = rate_control(rec)?;
    let mut o: EncoderOptions = vec![("preset", "ultrafast".into())];
    match rc {
        RateControl::Cqp => o.push(("qp", rec.cqp_value.unwrap_or(DEFAULT_QP).to_string())),
        RateControl::Vbr | RateControl::Cbr => match (rec.target_quality, bitrate(rec)) {
            (Some(q), _) => o.push(("crf", q.to_string())),
            (None, Some(b)) => o.push(("b", b)),
            (None, None) => {}
        },
    }
    o.push(("bf", b_frames.to_string()));
    o.push(("g", gop_frames(rec).to_string()));
    Ok(o)
}

/// Ordered encoder candidates for a profile.
///
/// `max_bframes` is the live encoder limit (`NV_ENC_CAPS_NUM_MAX_BFRAMES`
/// on NVIDIA). Pass `u32::MAX` when no limit is known.
pub fn candidates(
    profile: &GpuProfile,
    max_bframes: u32,
    preference: BackendPreference,
) -> Result<Vec<Candidate>, EncodeError> {
    let rec = &profile.recommended;
    let preferred = Codec::parse(&rec.codec)
        .ok_or_else(|| EncodeError::Profile(format!("unknown codec {}", rec.codec)))?;
    let bf = effective_b_frames(profile, max_bframes);
    let backend = match preference {
        BackendPreference::Software => Backend::Software,
        BackendPreference::Auto => match profile.architecture.vendor {
            Vendor::Nvidia => Backend::Nvenc,
            Vendor::Amd | Vendor::Intel => Backend::Vaapi,
        },
    };
    let mut out = Vec::new();
    for codec in codec_order(preferred) {
        let Some(encoder) = encoder_name(backend, codec) else {
            continue;
        };
        let option_sets = match backend {
            Backend::Nvenc => vec![nvenc_options(rec, bf)?],
            Backend::Vaapi => vaapi_option_sets(rec, codec, bf)?,
            Backend::Software => vec![software_options(rec, bf)?],
        };
        out.push(Candidate {
            encoder,
            backend,
            codec,
            vendor: profile.architecture.vendor,
            option_sets,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(text: &str) -> GpuProfile {
        GpuProfile::from_toml(text).unwrap()
    }

    fn turing() -> GpuProfile {
        profile(
            r#"
            [architecture]
            vendor = "nvidia"
            generation = "turing"
            [recommended]
            codec = "hevc"
            rate_control = "cqp"
            cqp_value = 22
            nvenc_preset = "p5"
            two_pass = "disabled"
            spatial_aq = true
            temporal_aq = true
            b_frames = 2
            keyframe_interval_sec = 2
            max_resolution = "1440p"
            fps = 60
            buffer_seconds = 60
            buffer_storage = "ram"
            "#,
        )
    }

    fn rdna4() -> GpuProfile {
        profile(
            r#"
            [architecture]
            vendor = "amd"
            generation = "rdna4"
            [recommended]
            codec = "av1"
            rate_control = "cqp"
            cqp_value = 24
            b_frames = 1
            keyframe_interval_sec = 2
            max_resolution = "1440p"
            fps = 60
            buffer_seconds = 60
            buffer_storage = "ram"
            "#,
        )
    }

    fn get<'a>(o: &'a EncoderOptions, k: &str) -> Option<&'a str> {
        o.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn nvenc_cqp_mapping() {
        let o = nvenc_options(&turing().recommended, 2).unwrap();
        assert_eq!(get(&o, "preset"), Some("p5"));
        assert_eq!(get(&o, "rc"), Some("constqp"));
        assert_eq!(get(&o, "qp"), Some("22"));
        assert_eq!(get(&o, "spatial-aq"), Some("1"));
        assert_eq!(get(&o, "temporal-aq"), Some("1"));
        assert_eq!(get(&o, "bf"), Some("2"));
        assert_eq!(get(&o, "g"), Some("120"));
        assert_eq!(get(&o, "multipass"), None);
    }

    #[test]
    fn nvenc_vbr_sets_multipass() {
        let mut p = turing();
        p.recommended.rate_control = "vbr".into();
        p.recommended.target_quality = Some(22);
        p.recommended.average_bitrate = Some(0);
        p.recommended.two_pass = Some("quarter_res".into());
        let o = nvenc_options(&p.recommended, 2).unwrap();
        assert_eq!(get(&o, "rc"), Some("vbr"));
        assert_eq!(get(&o, "cq"), Some("22"));
        assert_eq!(get(&o, "b"), Some("0"));
        assert_eq!(get(&o, "multipass"), Some("qres"));
        assert_eq!(get(&o, "qp"), None);
    }

    #[test]
    fn nvidia_candidates_clamp_b_frames() {
        let c = candidates(&turing(), 0, BackendPreference::Auto).unwrap();
        let names: Vec<_> = c.iter().map(|c| c.encoder).collect();
        assert_eq!(names, ["hevc_nvenc", "h264_nvenc"]);
        assert_eq!(get(&c[0].option_sets[0], "bf"), Some("0"));
    }

    #[test]
    fn av1_profile_falls_back_to_hevc_then_h264() {
        let c = candidates(&rdna4(), u32::MAX, BackendPreference::Auto).unwrap();
        let names: Vec<_> = c.iter().map(|c| c.encoder).collect();
        assert_eq!(names, ["av1_vaapi", "hevc_vaapi", "h264_vaapi"]);
    }

    #[test]
    fn vaapi_has_full_then_minimal_set() {
        let sets = vaapi_option_sets(&rdna4().recommended, Codec::Av1, 1).unwrap();
        assert_eq!(sets.len(), 2);
        assert_eq!(get(&sets[0], "bf"), Some("1"));
        assert_eq!(get(&sets[0], "global_quality"), Some("24"));
        assert_eq!(get(&sets[1], "bf"), None);
        assert_eq!(get(&sets[1], "rc_mode"), Some("CQP"));
        assert_eq!(get(&sets[1], "g"), Some("120"));
        let hevc = vaapi_option_sets(&rdna4().recommended, Codec::Hevc, 1).unwrap();
        assert_eq!(get(&hevc[0], "qp"), Some("24"));
    }

    #[test]
    fn auto_never_picks_software() {
        for p in [turing(), rdna4()] {
            let c = candidates(&p, u32::MAX, BackendPreference::Auto).unwrap();
            assert!(c.iter().all(|c| c.backend != Backend::Software));
        }
    }

    #[test]
    fn software_only_when_asked() {
        let c = candidates(&turing(), u32::MAX, BackendPreference::Software).unwrap();
        let names: Vec<_> = c.iter().map(|c| c.encoder).collect();
        assert_eq!(names, ["libx265", "libx264"]);
        assert_eq!(get(&c[0].option_sets[0], "qp"), Some("22"));
    }

    #[test]
    fn unknown_rate_control_is_an_error() {
        let mut p = turing();
        p.recommended.rate_control = "magic".into();
        assert!(candidates(&p, 2, BackendPreference::Auto).is_err());
    }

    #[test]
    fn candidates_carry_profile_vendor() {
        let nv = candidates(&turing(), u32::MAX, BackendPreference::Auto).unwrap();
        assert!(nv.iter().all(|c| c.vendor == Vendor::Nvidia));

        let amd = candidates(&rdna4(), u32::MAX, BackendPreference::Auto).unwrap();
        assert!(amd.iter().all(|c| c.vendor == Vendor::Amd));

        let mut intel_p = rdna4();
        intel_p.architecture.vendor = Vendor::Intel;
        let intel = candidates(&intel_p, u32::MAX, BackendPreference::Auto).unwrap();
        assert!(intel.iter().all(|c| c.vendor == Vendor::Intel));
    }
}
