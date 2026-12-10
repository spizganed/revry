//! Revry core: user config, GPU encoder profiles, the GPU prober and the
//! profile resolver, and the IPC protocol.

pub mod config;
pub mod gpu;
pub mod ipc;
pub mod profile;

pub use config::{CaptureMode, Config, ContainerKind, EncodeOverrides, HotkeyConfig};
pub use profile::{
    Architecture, GpuProfile, ProfileError, ProfileSet, Recommended, Vendor, cap_resolution,
    effective_b_frames, parse_max_resolution,
};
