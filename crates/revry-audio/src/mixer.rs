//! Track mixer: sums the captured streams of each track into fixed blocks.
//!
//! The mixer has no I/O. Time comes in as `pts_ns` on `CLOCK_MONOTONIC`
//! (see [`crate::monotonic_ns`]), the same clock as the video frames.

use std::collections::{HashMap, VecDeque};

use crate::rules::Track;

/// Sample rate of all tracks.
pub const SAMPLE_RATE: u32 = 48_000;
/// Interleaved channels (stereo).
pub const CHANNELS: usize = 2;
/// Frames in one block: 20 ms, one Opus frame.
pub const BLOCK_FRAMES: usize = 960;
/// Length of one block in nanoseconds.
pub const BLOCK_NS: i64 = 20_000_000;

/// A source that jumps by more than this many frames from its expected
/// position starts again at its new pts. Smaller jitter is ignored, so a
/// source stays continuous.
const RESYNC_FRAMES: i64 = BLOCK_FRAMES as i64;
/// Samples further than this ahead of the next block are dropped. This
/// limits memory when a pts is wrong.
const MAX_AHEAD_FRAMES: i64 = 2 * SAMPLE_RATE as i64;

/// One mixed block of one track.
#[derive(Debug, Clone, PartialEq)]
pub struct MixedBlock {
    pub track: Track,
    /// Time of the first frame, on `CLOCK_MONOTONIC`.
    pub pts_ns: i64,
    /// `BLOCK_FRAMES * CHANNELS` interleaved samples in `[-1, 1]`.
    pub samples: Vec<f32>,
}

#[derive(Debug)]
struct TrackMix {
    track: Track,
    /// Index of the next block to emit.
    next_block: i64,
    /// Summed samples from the start of `next_block`.
    acc: VecDeque<f32>,
}

#[derive(Debug)]
struct Source {
    track: Track,
    /// Frame index where the next chunk of this source starts.
    next_frame: i64,
}

/// Sums the streams of each track.
///
/// Block `k` of every track starts at `origin_ns + k * BLOCK_NS`.
/// `pop_ready` emits a block when `now` is `latency` past its end. Tracks
/// without a source give silence, so all tracks stay continuous and in
/// sync with video.
#[derive(Debug)]
pub struct Mixer {
    origin_ns: i64,
    latency_frames: i64,
    tracks: Vec<TrackMix>,
    sources: HashMap<u32, Source>,
}

impl Mixer {
    /// `tracks` in file order. `origin_ns` is the start of block 0.
    /// `latency_ns` is how long the mixer waits for late chunks.
    pub fn new(tracks: &[Track], origin_ns: i64, latency_ns: i64) -> Self {
        Self {
            origin_ns,
            latency_frames: ns_to_frames(latency_ns.max(0)),
            tracks: tracks
                .iter()
                .map(|&track| TrackMix {
                    track,
                    next_block: 0,
                    acc: VecDeque::new(),
                })
                .collect(),
            sources: HashMap::new(),
        }
    }

    fn frame_of(&self, pts_ns: i64) -> i64 {
        ns_to_frames(pts_ns - self.origin_ns)
    }

    /// Add interleaved stereo samples of source `id`. `pts_ns` is the time
    /// of the first frame. Samples for blocks that are already out are
    /// dropped (late join).
    pub fn push(&mut self, id: u32, track: Track, pts_ns: i64, samples: &[f32]) {
        let Some(t) = self.tracks.iter().position(|m| m.track == track) else {
            return;
        };
        let frames = (samples.len() / CHANNELS) as i64;
        let at = self.frame_of(pts_ns);
        let src = self.sources.entry(id).or_insert(Source {
            track,
            next_frame: at,
        });
        if src.track != track || (at - src.next_frame).abs() > RESYNC_FRAMES {
            *src = Source {
                track,
                next_frame: at,
            };
        }
        let first = src.next_frame;
        src.next_frame += frames;

        let mix = &mut self.tracks[t];
        let base = mix.next_block * BLOCK_FRAMES as i64;
        // Frame offsets from `base`: frames before the next block are
        // late, frames from `MAX_AHEAD_FRAMES` on are too far ahead.
        let start = (first - base).max(0);
        let end = (first + frames - base).min(MAX_AHEAD_FRAMES);
        if end <= start {
            return;
        }
        let (lo, hi) = (start as usize * CHANNELS, end as usize * CHANNELS);
        if mix.acc.len() < hi {
            mix.acc.resize(hi, 0.0);
        }
        let skip = (base + start - first) as usize * CHANNELS;
        for (d, s) in mix.acc.range_mut(lo..hi).zip(&samples[skip..]) {
            *d += s;
        }
    }

    /// The time when the next block is ready (see [`Mixer::pop_ready`]).
    pub fn next_ready_ns(&self) -> i64 {
        let next = self.tracks.iter().map(|m| m.next_block).min().unwrap_or(0);
        let ready_frame = (next + 1) * BLOCK_FRAMES as i64 + self.latency_frames;
        self.origin_ns + frames_to_ns(ready_frame)
    }

    /// Forget a source. Its next chunk starts again at its own pts.
    pub fn remove_source(&mut self, id: u32) {
        self.sources.remove(&id);
    }

    /// Emit all blocks that end at least `latency` before `now_ns`.
    /// Blocks come in time order for each track.
    pub fn pop_ready(&mut self, now_ns: i64) -> Vec<MixedBlock> {
        let ready_end = self.frame_of(now_ns) - self.latency_frames;
        let mut out = Vec::new();
        for mix in &mut self.tracks {
            while (mix.next_block + 1) * BLOCK_FRAMES as i64 <= ready_end {
                let n = BLOCK_FRAMES * CHANNELS;
                let take = n.min(mix.acc.len());
                let mut samples: Vec<f32> =
                    mix.acc.drain(..take).map(|s| s.clamp(-1.0, 1.0)).collect();
                samples.resize(n, 0.0);
                out.push(MixedBlock {
                    track: mix.track,
                    pts_ns: self.origin_ns + mix.next_block * BLOCK_NS,
                    samples,
                });
                mix.next_block += 1;
            }
        }
        out
    }
}

/// The time of frame `frames`, rounded up, so that `ns_to_frames` of the
/// result is `frames`.
fn frames_to_ns(frames: i64) -> i64 {
    let rate = i128::from(SAMPLE_RATE);
    ((i128::from(frames) * 1_000_000_000 + rate - 1).div_euclid(rate)) as i64
}

fn ns_to_frames(ns: i64) -> i64 {
    (i128::from(ns) * i128::from(SAMPLE_RATE)).div_euclid(1_000_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: i64 = 5_000_000_000;

    fn constant(v: f32, frames: usize) -> Vec<f32> {
        vec![v; frames * CHANNELS]
    }

    fn mixer() -> Mixer {
        Mixer::new(&[Track::Game, Track::Comms], ORIGIN, 0)
    }

    fn of(blocks: &[MixedBlock], t: Track) -> Vec<&MixedBlock> {
        blocks.iter().filter(|b| b.track == t).collect()
    }

    #[test]
    fn sums_sources_of_one_track() {
        let mut m = mixer();
        m.push(1, Track::Game, ORIGIN, &constant(0.25, BLOCK_FRAMES));
        m.push(2, Track::Game, ORIGIN, &constant(0.5, BLOCK_FRAMES));
        m.push(3, Track::Comms, ORIGIN, &constant(-0.5, BLOCK_FRAMES));
        let b = m.pop_ready(ORIGIN + BLOCK_NS);
        assert_eq!(b.len(), 2);
        let g = of(&b, Track::Game);
        assert!(g[0].samples.iter().all(|s| (*s - 0.75).abs() < 1e-6));
        assert_eq!(g[0].pts_ns, ORIGIN);
        assert_eq!(g[0].samples.len(), BLOCK_FRAMES * CHANNELS);
        assert!(of(&b, Track::Comms)[0].samples.iter().all(|s| *s == -0.5));
    }

    #[test]
    fn next_ready_is_the_first_time_a_block_pops() {
        let mut m = Mixer::new(&[Track::Game], ORIGIN, 30_000_000);
        let t = m.next_ready_ns();
        assert_eq!(t, ORIGIN + BLOCK_NS + 30_000_000);
        assert!(m.pop_ready(t - 1).is_empty());
        assert_eq!(m.pop_ready(t).len(), 1);
        assert_eq!(m.next_ready_ns(), t + BLOCK_NS);
    }

    #[test]
    fn late_and_partial_chunks_add_at_their_offset() {
        let mut m = mixer();
        m.push(1, Track::Game, ORIGIN, &constant(0.5, BLOCK_FRAMES));
        let _ = m.pop_ready(ORIGIN + BLOCK_NS);
        // Half of this chunk is late (block 0 is out); the rest goes to
        // the start of block 1.
        m.push(
            2,
            Track::Game,
            ORIGIN + BLOCK_NS / 2,
            &constant(0.25, BLOCK_FRAMES),
        );
        let b = m.pop_ready(ORIGIN + 2 * BLOCK_NS);
        let g = &of(&b, Track::Game)[0].samples;
        let half = BLOCK_FRAMES / 2 * CHANNELS;
        assert!(g[..half].iter().all(|s| *s == 0.25));
        assert!(g[half..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn clamps() {
        let mut m = mixer();
        m.push(1, Track::Game, ORIGIN, &constant(0.8, BLOCK_FRAMES));
        m.push(2, Track::Game, ORIGIN, &constant(0.8, BLOCK_FRAMES));
        m.push(3, Track::Comms, ORIGIN, &constant(-0.9, BLOCK_FRAMES));
        m.push(4, Track::Comms, ORIGIN, &constant(-0.9, BLOCK_FRAMES));
        let b = m.pop_ready(ORIGIN + BLOCK_NS);
        assert!(of(&b, Track::Game)[0].samples.iter().all(|s| *s == 1.0));
        assert!(of(&b, Track::Comms)[0].samples.iter().all(|s| *s == -1.0));
    }

    #[test]
    fn missing_stream_gives_silence() {
        let mut m = mixer();
        m.push(1, Track::Game, ORIGIN, &constant(0.1, 3 * BLOCK_FRAMES));
        let b = m.pop_ready(ORIGIN + 3 * BLOCK_NS);
        let c = of(&b, Track::Comms);
        assert_eq!(c.len(), 3);
        assert!(c.iter().all(|b| b.samples.iter().all(|s| *s == 0.0)));
        let pts: Vec<i64> = c.iter().map(|b| b.pts_ns).collect();
        assert_eq!(pts, [ORIGIN, ORIGIN + BLOCK_NS, ORIGIN + 2 * BLOCK_NS]);
        // A track not in the mixer is ignored.
        m.push(9, Track::Mic, ORIGIN, &constant(1.0, BLOCK_FRAMES));
        assert!(m.pop_ready(ORIGIN + 3 * BLOCK_NS).is_empty());
    }

    #[test]
    fn late_join_lands_at_its_pts() {
        let mut m = mixer();
        assert_eq!(m.pop_ready(ORIGIN + 2 * BLOCK_NS).len(), 4);
        // Starts 10 ms before the next block: that half is already out.
        let start = ORIGIN + 2 * BLOCK_NS - BLOCK_NS / 2;
        m.push(1, Track::Game, start, &constant(0.5, 2 * BLOCK_FRAMES));
        let b = m.pop_ready(ORIGIN + 4 * BLOCK_NS);
        let g = of(&b, Track::Game);
        assert_eq!(g.len(), 2);
        assert!(g[0].samples.iter().all(|s| *s == 0.5));
        // The second block holds the last half block of the source.
        let half = BLOCK_FRAMES / 2 * CHANNELS;
        assert!(g[1].samples[..half].iter().all(|s| *s == 0.5));
        assert!(g[1].samples[half..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn jitter_keeps_source_continuous() {
        let mut m = mixer();
        m.push(1, Track::Game, ORIGIN, &constant(0.5, BLOCK_FRAMES / 2));
        // 3 ms late: still placed right after the first chunk.
        m.push(
            1,
            Track::Game,
            ORIGIN + 13_000_000,
            &constant(0.5, BLOCK_FRAMES / 2),
        );
        let b = m.pop_ready(ORIGIN + BLOCK_NS);
        assert!(of(&b, Track::Game)[0].samples.iter().all(|s| *s == 0.5));
    }

    #[test]
    fn waits_for_latency() {
        let mut m = Mixer::new(&[Track::Game], ORIGIN, 40_000_000);
        assert!(m.pop_ready(ORIGIN + BLOCK_NS).is_empty());
        assert_eq!(m.pop_ready(ORIGIN + 3 * BLOCK_NS).len(), 1);
    }
}
