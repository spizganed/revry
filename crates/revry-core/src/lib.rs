//! Revry core: GPU encoder profiles and the profile resolver.

pub mod ipc;
pub mod profile;

pub use profile::{
    Architecture, GpuProfile, ProfileError, ProfileSet, Recommended, Vendor, effective_b_frames,
};
