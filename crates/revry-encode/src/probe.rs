//! Live encoder probe.
//!
//! FFmpeg does not show `NV_ENC_CAPS_*` or the VA-API config attributes
//! (a failed open is the signal). The probe opens a small encoder for each
//! codec and sees whether it opens. It returns [`EncoderCaps`], which `revry-core`
//! maps to a profile generation.
//!
//! Every open closes before the next one starts, and the probe runs before
//! the recording encoder opens. This keeps at most one NVENC session open,
//! which the NVIDIA 620 driver needs (see the lock in `tests/hardware.rs`).

use std::sync::OnceLock;

use revry_core::Vendor;
use revry_core::gpu::EncoderCaps;

use crate::backend::{Backend, Candidate, Codec, EncoderOptions, encoder_name};
use crate::encoder::Encoder;

/// Size of the probe encoder. Above the minimum of every encoder.
const SIZE: u32 = 256;
/// The most B-frames that a profile asks for. The probe tests up to here.
const MAX_PROBED_BFRAMES: u32 = 2;

static CACHE: OnceLock<Option<EncoderCaps>> = OnceLock::new();

/// Probe the encoders of the GPU `vendor`.
///
/// Runs the probe once per process and keeps the result. `None` when no
/// hardware encoder opens (no GPU, no driver, or an FFmpeg without the
/// encoders). Call it before the first recording encoder opens. The first
/// call decides the result: a process has one encoding GPU.
pub fn probe(vendor: Vendor) -> Option<EncoderCaps> {
    *CACHE.get_or_init(|| {
        let backend = match vendor {
            Vendor::Nvidia => Backend::Nvenc,
            Vendor::Amd | Vendor::Intel => Backend::Vaapi,
        };
        let caps = caps_from(vendor, |codec, bframes| {
            opens(vendor, backend, codec, bframes)
        });
        match &caps {
            Some(c) => log::info!("encoder probe: {c:?}"),
            None => log::warn!("encoder probe: no hardware encoder opened"),
        }
        caps
    })
}

/// Build the caps from `opens(codec, b_frames)`. Pure: the tests give it a
/// fake. `None` when no codec opens.
fn caps_from(vendor: Vendor, mut opens: impl FnMut(Codec, u32) -> bool) -> Option<EncoderCaps> {
    let h264 = opens(Codec::H264, 0);
    let hevc = opens(Codec::Hevc, 0);
    let av1 = opens(Codec::Av1, 0);
    if !(h264 || hevc || av1) {
        return None;
    }
    // Only NVENC has a B-frame limit that profiles depend on. VA-API
    // profiles use no B-frames.
    let max_bframes = if vendor == Vendor::Nvidia {
        let codec = if hevc { Codec::Hevc } else { Codec::H264 };
        (1..=MAX_PROBED_BFRAMES)
            .rev()
            .find(|&b| opens(codec, b))
            .unwrap_or(0)
    } else {
        u32::MAX
    };
    Some(EncoderCaps {
        h264,
        hevc,
        av1,
        max_bframes,
    })
}

/// `true` if the encoder opens with `b_frames` B-frames. The encoder
/// closes when this returns.
fn opens(vendor: Vendor, backend: Backend, codec: Codec, b_frames: u32) -> bool {
    let Some(encoder) = encoder_name(backend, codec) else {
        return false;
    };
    let options: EncoderOptions = vec![("bf", b_frames.to_string())];
    let candidate = Candidate {
        encoder,
        backend,
        codec,
        vendor,
        option_sets: vec![options],
    };
    let ok = Encoder::open(&[candidate], SIZE, SIZE, 30).is_ok();
    log::debug!("encoder probe: {encoder} bf={b_frames}: {ok}");
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_opens_gives_none() {
        assert_eq!(caps_from(Vendor::Nvidia, |_, _| false), None);
    }

    #[test]
    fn nvidia_limit_is_the_highest_working_count() {
        let caps =
            |max: u32| caps_from(Vendor::Nvidia, |c, b| c != Codec::Av1 && b <= max).unwrap();
        assert_eq!(caps(2).max_bframes, 2);
        assert_eq!(caps(1).max_bframes, 1);
        assert_eq!(caps(0).max_bframes, 0);
        let c = caps(2);
        assert!(c.h264 && c.hevc && !c.av1);
    }

    #[test]
    fn nvidia_probes_b_frames_on_h264_without_hevc() {
        let mut seen = Vec::new();
        let c = caps_from(Vendor::Nvidia, |codec, b| {
            seen.push((codec, b));
            codec == Codec::H264
        })
        .unwrap();
        assert_eq!(c.max_bframes, 2);
        assert!(seen.contains(&(Codec::H264, 2)));
        assert!(!seen.contains(&(Codec::Hevc, 2)));
    }

    #[test]
    fn vaapi_does_not_probe_b_frames() {
        let mut calls = 0;
        let c = caps_from(Vendor::Amd, |codec, _| {
            calls += 1;
            codec != Codec::Av1
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(c.max_bframes, u32::MAX);
        assert!(!c.av1);
    }
}
