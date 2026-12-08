//! Revry audio: per-app capture from PipeWire, track routing and the
//! track mixer. Design: `docs/design/audio.md`.
//!
//! - [`rules`]: the tracks, the routing rules and the pure classifier.
//! - [`graph`]: the audio nodes of the PipeWire graph as plain data.
//! - [`mixer`]: sums the streams of each track into 20 ms blocks.
//! - [`capture`] (Linux): the registry watcher and one capture stream for
//!   each routed node.

#[cfg(target_os = "linux")]
pub mod capture;
pub mod graph;
pub mod mixer;
pub mod rules;

#[cfg(target_os = "linux")]
pub use capture::{AudioCapture, AudioChunk, AudioError};
pub use graph::{CaptureTarget, Graph, NodeInfo, NodeKind, parse_default_source};
pub use mixer::{BLOCK_FRAMES, BLOCK_NS, CHANNELS, MixedBlock, Mixer, SAMPLE_RATE};
pub use rules::{AudioConfig, RoutingRules, Track, classify};

/// Reads `CLOCK_MONOTONIC` in nanoseconds.
///
/// Video frames use the same clock (`revry_capture::monotonic_ns`, and the
/// PipeWire buffer header, which PipeWire fills from `CLOCK_MONOTONIC`).
/// Audio and video pts thus compare without a conversion.
pub fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out pointer. CLOCK_MONOTONIC always exists on Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}
